//! The one way user code sends an HTTP request (`ctx.fetch` today, a web-API `fetch` later).
//!
//! Everything is enforced here, in Rust, so no JavaScript wrapper has to be trusted:
//! - every hop (the first request and each followed redirect) runs the full `netguard` check and
//!   connects to the address that was checked, never to a name resolved a second time;
//! - no proxies, no cookies, no automatic redirects (this module follows them itself, so it can check
//!   each one), HTTP/1 only, one connection per request;
//! - one deadline covers every hop and the body read; the response body is capped while it streams;
//! - error messages are short and never carry the addresses a name resolved to.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine as _;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{self, HeaderMap};
use reqwest::{Method, Url};

use crate::limits::{
    FETCH_CONNECT_TIMEOUT, FETCH_LIMIT, MAX_FETCH_BODY_BYTES, MAX_FETCH_HEADER_BYTES,
    MAX_FETCH_REDIRECTS, MAX_FETCH_REQUEST_BYTES,
};

/// What to do with a 301/302/303/307/308 response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redirect {
    /// Follow up to `Options::max_redirects`, checking every hop.
    Follow,
    /// Return the 3xx response as is.
    Manual,
    /// Fail on any redirect.
    Error,
}

/// What to do with `user:pass@` in the URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlCredentials {
    /// Send them as `Authorization: Basic` on the first hop (unless the caller set an `Authorization`
    /// header) and strip them from the URL. This is what `ctx.fetch` has always done.
    BasicAuth,
    /// Fail, as the fetch standard does.
    Refuse,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub redirect: Redirect,
    /// Only the URL the caller passed is looked at: credentials in a redirect's `Location` are always refused.
    pub url_credentials: UrlCredentials,
    pub max_redirects: usize,
    /// Covers every hop, including reading the body.
    pub deadline: Duration,
    pub max_response_bytes: u64,
    pub max_request_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            redirect: Redirect::Follow,
            url_credentials: UrlCredentials::Refuse,
            max_redirects: MAX_FETCH_REDIRECTS,
            deadline: FETCH_LIMIT,
            max_response_bytes: MAX_FETCH_BODY_BYTES,
            max_request_bytes: MAX_FETCH_REQUEST_BYTES,
        }
    }
}

pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Option<Vec<u8>>,
}

pub struct Response {
    pub status: u16,
    pub headers: HeaderMap,
    /// The URL of the last hop.
    pub url: Url,
    pub redirected: bool,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub enum Error {
    /// The body went over `max_response_bytes`. The status and headers are kept: they are often enough
    /// to decide (a 404 with a huge page, for instance).
    BodyTooLarge {
        status: u16,
        headers: HeaderMap,
    },
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::BodyTooLarge { .. } => f.write_str("fetch: response body exceeds the limit"),
            Error::Failed(message) => f.write_str(message),
        }
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Error::Failed(message)
    }
}

fn fail(message: &str) -> Error {
    Error::Failed(message.to_string())
}

/// Sends the request through the guard. See the module docs for what that means.
pub async fn send(req: Request, opts: &Options) -> Result<Response, Error> {
    match tokio::time::timeout(opts.deadline, run(req, opts)).await {
        Ok(result) => result,
        Err(_) => Err(fail("fetch: timed out")),
    }
}

/// Request headers that must not follow a redirect to another origin.
const SENSITIVE_HEADERS: [&str; 6] = [
    "authorization",
    "cookie",
    "cookie2",
    "proxy-authorization",
    "x-api-key",
    "x-auth-token",
];

/// Headers that describe a request body, dropped when a redirect turns the request into a bodiless GET.
const BODY_HEADERS: [&str; 5] = [
    "content-type",
    "content-length",
    "content-encoding",
    "content-language",
    "content-location",
];

/// Headers that frame or manage the connection are not the caller's to set: the client writes its own,
/// and a caller-chosen `Content-Length`, `Transfer-Encoding` or `Upgrade` is how requests get smuggled
/// or desynchronised. `Proxy-*` goes too (there is no proxy).
const FRAMING_HEADERS: [&str; 8] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
    "keep-alive",
    "expect",
    "trailer",
];

fn strip_framing_headers(headers: &mut HeaderMap) {
    let names: Vec<_> = headers
        .keys()
        .filter(|name| {
            FRAMING_HEADERS.contains(&name.as_str()) || name.as_str().starts_with("proxy-")
        })
        .cloned()
        .collect();
    for name in names {
        headers.remove(name);
    }
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (bytes.get(i + 1).and_then(|b| hex(*b)), bytes.get(i + 2).and_then(|b| hex(*b)))
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Moves `user:pass@` from the URL into an `Authorization: Basic` header, as reqwest did on its own
/// before requests went through this module. An `Authorization` the caller set wins.
fn userinfo_to_basic_auth(url: &mut Url, headers: &mut HeaderMap) {
    if !headers.contains_key(header::AUTHORIZATION) {
        let decode = |text: &str| String::from_utf8_lossy(&percent_decode(text)).into_owned();
        let user = decode(url.username());
        let pass = decode(url.password().unwrap_or_default());
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        if let Ok(mut value) = header::HeaderValue::from_str(&format!("Basic {token}")) {
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
}

async fn run(req: Request, opts: &Options) -> Result<Response, Error> {
    let Request {
        mut method,
        url,
        mut headers,
        mut body,
    } = req;
    // Forbidden by the fetch standard too: nothing a script needs, and CONNECT/TRACE are for proxies and
    // debugging. The standard compares case-insensitively, and `Method` keeps the case of an extension method.
    if ["CONNECT", "TRACE", "TRACK"]
        .iter()
        .any(|forbidden| method.as_str().eq_ignore_ascii_case(forbidden))
    {
        return Err(fail("fetch: method not allowed"));
    }
    if body
        .as_ref()
        .is_some_and(|b| b.len() as u64 > opts.max_request_bytes)
    {
        return Err(Error::Failed(format!(
            "fetch: request body exceeds the limit of {} bytes",
            opts.max_request_bytes
        )));
    }
    // The Host header names the destination: it comes from the URL, never from the caller.
    headers.remove(header::HOST);
    strip_framing_headers(&mut headers);
    let mut url = Url::parse(&url).map_err(|_| fail("invalid url"))?;
    let mut redirects = 0;
    loop {
        if has_userinfo(&url) {
            // Only the caller's own URL may carry credentials, never a `Location` the server chose.
            if redirects > 0 || opts.url_credentials == UrlCredentials::Refuse {
                return Err(fail("fetch: urls with credentials are not allowed"));
            }
            userinfo_to_basic_auth(&mut url, &mut headers);
        }
        let checked = crate::netguard::check(&url).await?;
        let client = pinned_client(&checked.host, checked.addr)?;
        let mut request = client
            .request(method.clone(), url.clone())
            .headers(headers.clone());
        if let Some(body) = &body {
            request = request.body(body.clone());
        }
        let response = request.send().await.map_err(|err| send_error(&err))?;
        let status = response.status().as_u16();
        let header_bytes: usize = response
            .headers()
            .iter()
            .map(|(n, v)| n.as_str().len() + v.len())
            .sum();
        if header_bytes > MAX_FETCH_HEADER_BYTES {
            return Err(fail("fetch: response headers too large"));
        }
        if !is_redirect(status) || opts.redirect == Redirect::Manual {
            return finish(response, url, redirects > 0, opts).await;
        }
        if opts.redirect == Redirect::Error {
            return Err(fail("fetch: redirects are not allowed"));
        }
        let next = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|location| url.join(location).ok())
            .ok_or_else(|| fail("fetch: redirect without a valid location"))?;
        // The redirect response is not read: dropping it closes its connection.
        drop(response);
        redirects += 1;
        if redirects > opts.max_redirects {
            return Err(fail("fetch: too many redirects"));
        }
        // 303 always becomes a GET (a HEAD stays one); 301/302 only rewrite a POST; 307/308 repeat the request.
        if status == 303 || (matches!(status, 301 | 302) && method == Method::POST) {
            if method != Method::HEAD {
                method = Method::GET;
            }
            body = None;
            for name in BODY_HEADERS {
                headers.remove(name);
            }
        }
        if next.origin() != url.origin() {
            for name in SENSITIVE_HEADERS {
                headers.remove(name);
            }
        }
        url = next;
    }
}

/// Reads the body of the final response, stopping as soon as it goes over the cap.
async fn finish(
    mut response: reqwest::Response,
    url: Url,
    redirected: bool,
    opts: &Options,
) -> Result<Response, Error> {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let too_large = |headers: HeaderMap| Error::BodyTooLarge { status, headers };
    if response
        .content_length()
        .is_some_and(|len| len > opts.max_response_bytes)
    {
        return Err(too_large(headers));
    }
    // Content-Length was checked against the cap above, so this is bounded; it spares regrowing the buffer.
    let announced = response.content_length().unwrap_or(0).min(opts.max_response_bytes);
    let mut body = Vec::with_capacity(usize::try_from(announced).unwrap_or(0));
    while let Some(chunk) = response.chunk().await.map_err(|err| send_error(&err))? {
        if (body.len() as u64).saturating_add(chunk.len() as u64) > opts.max_response_bytes {
            return Err(too_large(headers));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Response {
        status,
        headers,
        url,
        redirected,
        body,
    })
}

/// reqwest's own text can include the resolved address: say only what kind of failure it was.
fn send_error(err: &reqwest::Error) -> Error {
    fail(if err.is_timeout() {
        "fetch: timed out"
    } else if err.is_connect() {
        "fetch: could not connect"
    } else {
        "fetch: request failed"
    })
}

/// Clients already built, keyed by (host, IP that passed the guard). Building one costs ~11 ms of CPU
/// (TLS roots and connector); with one per request it was 28% of the engine's CPU at 50 tenants. The IP
/// is part of the key: if the name resolves to another one, it is another client, and the guard runs on every request.
static CLIENTS: LazyLock<Mutex<HashMap<(String, SocketAddr), reqwest::Client>>> =
    LazyLock::new(Default::default);
/// Cap on cached clients: when full, one is evicted, not all of them.
const CLIENTS_MAX: usize = 256;
static CLIENT_BUILDS: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
fn client_builds() -> u64 {
    CLIENT_BUILDS.load(Ordering::Relaxed)
}

#[cfg(test)]
fn client_cached(host: &str, addr: SocketAddr) -> bool {
    CLIENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&(host.to_string(), addr))
}

/// The resolver of last resort: it always fails. The pin (`ClientBuilder::resolve`) answers for the checked
/// host before the resolver is asked; if that ever missed, the system resolver would reopen DNS rebinding,
/// so a miss is an error instead.
struct NoLookup;

impl Resolve for NoLookup {
    fn resolve(&self, _name: Name) -> Resolving {
        Box::pin(async { Err::<Addrs, _>("unpinned lookup refused".into()) })
    }
}

/// The client for (host, pinned IP): reqwest does not resolve the name again, there are no proxies from
/// the environment forwarding elsewhere, and no cookies (nothing carries over from one request to another
/// except the connection). The client is cached, not the connection: with no idle pool and HTTP/1 only, each
/// request opens its own connection, and two tenants never share one. There is no client-level timeout:
/// the deadline differs per call and `send` enforces it around the whole thing.
fn pinned_client(host: &str, addr: SocketAddr) -> Result<reqwest::Client, Error> {
    let key = (host.to_string(), addr);
    if let Some(client) = CLIENTS.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .connect_timeout(FETCH_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(host, addr)
        .dns_resolver(Arc::new(NoLookup))
        .pool_max_idle_per_host(0)
        .http1_only()
        .build()
        .map_err(|_| fail("could not build the network client"))?;
    CLIENT_BUILDS.fetch_add(1, Ordering::Relaxed);
    let mut clients = CLIENTS.lock().unwrap_or_else(|e| e.into_inner());
    if clients.len() >= CLIENTS_MAX
        && !clients.contains_key(&key)
        && let Some(old) = clients.keys().next().cloned()
    {
        clients.remove(&old);
    }
    Ok(clients.entry(key).or_insert(client).clone())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::netguard::{LOOPBACK_TEST_LOCK, allow_loopback};

    // ---- a tiny HTTP/1 server on 127.0.0.1 ----------------------------------------------------

    struct Req {
        head: String,
        body: Vec<u8>,
    }

    impl Req {
        fn line(&self) -> &str {
            self.head.lines().next().unwrap_or_default()
        }
        /// The value of a header, looked up case-insensitively by name.
        fn header(&self, name: &str) -> Option<&str> {
            self.head.lines().skip(1).find_map(|l| {
                let (n, v) = l.split_once(':')?;
                n.eq_ignore_ascii_case(name).then(|| v.trim())
            })
        }
        fn has_header(&self, name: &str) -> bool {
            self.head
                .to_ascii_lowercase()
                .contains(&format!("\r\n{name}:"))
        }
    }

    struct Reply {
        bytes: Vec<u8>,
        delay: Duration,
        /// Keeps the connection open this long after writing, to stall a body read.
        hold: Duration,
    }

    fn reply(status: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("\r\n");
        out.push_str(body);
        Reply {
            bytes: out.into_bytes(),
            delay: Duration::ZERO,
            hold: Duration::ZERO,
        }
    }

    fn redirect(status: &str, location: &str) -> Reply {
        reply(status, &[("Location", location)], "")
    }

    /// A 200 with a chunked body of `len` bytes (no Content-Length).
    fn chunked(len: usize) -> Reply {
        let mut bytes =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        bytes.extend_from_slice(format!("{len:x}\r\n").as_bytes());
        bytes.extend(vec![b'a'; len]);
        bytes.extend_from_slice(b"\r\n0\r\n\r\n");
        Reply {
            bytes,
            delay: Duration::ZERO,
            hold: Duration::ZERO,
        }
    }

    struct Server {
        port: u16,
        seen: Arc<Mutex<Vec<Req>>>,
    }

    impl Server {
        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }
        fn hits(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
        fn with<T>(&self, n: usize, f: impl FnOnce(&Req) -> T) -> T {
            f(&self.seen.lock().unwrap()[n])
        }
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> Req {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break buf.len();
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let length = head
            .to_ascii_lowercase()
            .lines()
            .find_map(|l| {
                l.strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
            })
            .unwrap_or(0);
        while buf.len() < head_end + length {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Req {
            head,
            body: buf[head_end.min(buf.len())..].to_vec(),
        }
    }

    /// `handler(request, own port)` decides each answer. Every request is logged before it is answered.
    async fn serve(handler: impl Fn(&Req, u16) -> Reply + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (handler, log) = (handler.clone(), log.clone());
                tokio::spawn(async move {
                    let req = read_request(&mut sock).await;
                    let answer = handler(&req, port);
                    log.lock().unwrap().push(req);
                    tokio::time::sleep(answer.delay).await;
                    let _ = sock.write_all(&answer.bytes).await;
                    tokio::time::sleep(answer.hold).await;
                });
            }
        });
        Server { port, seen }
    }

    /// Holds the lock on the process-global loopback switch for the test and sets it.
    async fn loopback(allow: bool) -> tokio::sync::MutexGuard<'static, ()> {
        let guard = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(allow);
        guard
    }

    fn get(url: &str) -> Request {
        Request {
            method: Method::GET,
            url: url.to_string(),
            headers: HeaderMap::new(),
            body: None,
        }
    }

    fn opts(redirect: Redirect) -> Options {
        Options {
            redirect,
            ..Options::default()
        }
    }

    async fn err_of(req: Request, opts: &Options) -> String {
        match send(req, opts).await {
            Ok(r) => panic!("expected an error, got status {}", r.status),
            Err(err) => err.to_string(),
        }
    }

    // ---- redirects ----------------------------------------------------------------------------

    #[tokio::test]
    async fn manual_returns_the_redirect_as_is() {
        let _serial = loopback(true).await;
        let server = serve(|_, _| redirect("302 Found", "/elsewhere")).await;
        let res = send(get(&server.url("/start")), &opts(Redirect::Manual))
            .await
            .unwrap();
        assert_eq!(res.status, 302);
        assert_eq!(res.headers["location"], "/elsewhere");
        assert!(!res.redirected);
        assert_eq!(server.hits(), 1);
    }

    #[tokio::test]
    async fn error_mode_fails_on_a_redirect() {
        let _serial = loopback(true).await;
        let server = serve(|_, _| redirect("302 Found", "/elsewhere")).await;
        let err = err_of(get(&server.url("/")), &opts(Redirect::Error)).await;
        assert_eq!(err, "fetch: redirects are not allowed");
        assert_eq!(server.hits(), 1);
    }

    #[tokio::test]
    async fn redirects_to_internal_addresses_are_refused_before_connecting() {
        let _serial = loopback(true).await;
        let denied = crate::netguard::DENIED;
        for (status, target, expected) in [
            ("302 Found", "http://169.254.169.254/latest/meta-data/", denied),
            ("307 Temporary Redirect", "http://169.254.169.254/", denied),
            ("302 Found", "http://10.0.0.5/admin", denied),
            ("307 Temporary Redirect", "http://10.0.0.5:8080/", denied),
            ("301 Moved Permanently", "http://[fd00::1]/", denied),
            ("302 Found", "http://[fd00:ec2::254]/", denied),
            ("302 Found", "http://100.100.100.200/", denied),
            ("302 Found", "file:///etc/passwd", "fetch: only http and https"),
            ("302 Found", "http://user:pw@8.8.8.8/", "fetch: urls with credentials are not allowed"),
        ] {
            let server = serve(move |_, _| redirect(status, target)).await;
            // BasicAuth applies to the caller's URL only: a Location with credentials is still refused.
            let options = Options {
                url_credentials: UrlCredentials::BasicAuth,
                ..opts(Redirect::Follow)
            };
            let err = err_of(get(&server.url("/")), &options).await;
            assert_eq!(err, expected, "{target}");
            assert!(
                !err.contains("169.254") && !err.contains("10.0.0.5"),
                "{err}"
            );
            assert_eq!(server.hits(), 1, "{target}: only the first hop connected");
        }
    }

    #[tokio::test]
    async fn redirect_to_a_localhost_name_is_refused_by_name() {
        let _serial = loopback(true).await;
        // The first hop needs loopback; by the time the redirect is followed it is off.
        let server = serve(|_, port| {
            allow_loopback(false);
            redirect("302 Found", &format!("http://app.localhost:{port}/secret"))
        })
        .await;
        let err = err_of(get(&server.url("/")), &opts(Redirect::Follow)).await;
        assert_eq!(err, "fetch: destination not allowed (internal network)");
        assert_eq!(server.hits(), 1);
    }

    #[tokio::test]
    async fn redirect_loop_stops_at_the_limit() {
        let _serial = loopback(true).await;
        let server = serve(|_, _| redirect("302 Found", "/again")).await;
        let options = Options {
            max_redirects: 3,
            ..opts(Redirect::Follow)
        };
        let err = err_of(get(&server.url("/")), &options).await;
        assert_eq!(err, "fetch: too many redirects");
        assert_eq!(server.hits(), 4, "the request and three followed redirects");
    }

    #[tokio::test]
    async fn follow_resolves_relative_locations_and_reports_the_final_url() {
        let _serial = loopback(true).await;
        let server = serve(|req, _| {
            if req.line().starts_with("GET /a/b ") {
                redirect("302 Found", "../c?x=1")
            } else {
                reply("200 OK", &[], "done")
            }
        })
        .await;
        let res = send(get(&server.url("/a/b")), &opts(Redirect::Follow))
            .await
            .unwrap();
        assert_eq!((res.status, res.body.as_slice()), (200, b"done".as_slice()));
        assert!(res.redirected);
        assert_eq!(res.url.path(), "/c");
        assert_eq!(res.url.query(), Some("x=1"));
    }

    #[tokio::test]
    async fn follow_without_a_usable_location_fails() {
        let _serial = loopback(true).await;
        for response in [
            reply("302 Found", &[], ""),
            redirect("302 Found", "http://[bad"),
        ] {
            let bytes = Arc::new(response.bytes);
            let server = serve(move |_, _| Reply {
                bytes: bytes.to_vec(),
                delay: Duration::ZERO,
                hold: Duration::ZERO,
            })
            .await;
            let err = err_of(get(&server.url("/")), &opts(Redirect::Follow)).await;
            assert_eq!(err, "fetch: redirect without a valid location");
        }
    }

    #[tokio::test]
    async fn redirects_rewrite_the_method_like_the_fetch_standard() {
        let _serial = loopback(true).await;
        // (status, method sent, expected method on the second hop, body kept)
        for (status, method, expected, kept) in [
            ("303 See Other", Method::POST, "GET", false),
            ("303 See Other", Method::PUT, "GET", false),
            ("303 See Other", Method::HEAD, "HEAD", false),
            ("301 Moved Permanently", Method::POST, "GET", false),
            ("302 Found", Method::POST, "GET", false),
            ("302 Found", Method::PUT, "PUT", true),
            ("307 Temporary Redirect", Method::POST, "POST", true),
            ("308 Permanent Redirect", Method::PUT, "PUT", true),
        ] {
            let server = serve(move |req, _| {
                if req.line().contains(" /first ") {
                    redirect(status, "/second")
                } else {
                    reply("200 OK", &[], "")
                }
            })
            .await;
            let mut headers = HeaderMap::new();
            headers.insert("content-type", "text/plain".parse().unwrap());
            let request = Request {
                method: method.clone(),
                url: server.url("/first"),
                headers,
                body: (method != Method::HEAD).then(|| b"payload".to_vec()),
            };
            send(request, &opts(Redirect::Follow)).await.unwrap();
            assert_eq!(server.hits(), 2, "{status} {method}");
            server.with(1, |second| {
                assert!(
                    second.line().starts_with(&format!("{expected} /second ")),
                    "{status} {method}: {}",
                    second.line()
                );
                assert_eq!(
                    second.body.as_slice(),
                    if kept { b"payload".as_slice() } else { b"" },
                    "{status} {method}"
                );
                assert_eq!(second.has_header("content-type"), kept, "{status} {method}");
            });
        }
    }

    #[tokio::test]
    async fn cross_origin_redirect_strips_credentials_but_same_origin_keeps_them() {
        let _serial = loopback(true).await;
        let other = serve(|_, _| reply("200 OK", &[], "")).await;
        let target = other.url("/landing");
        let origin = serve(move |req, _| {
            if req.line().contains(" /cross ") {
                redirect("302 Found", &target)
            } else if req.line().contains(" /same ") {
                redirect("302 Found", "/landing")
            } else {
                reply("200 OK", &[], "")
            }
        })
        .await;
        let with_credentials = |url: String| {
            let mut headers = HeaderMap::new();
            for (name, value) in [
                ("authorization", "Bearer t"),
                ("cookie", "s=1"),
                ("proxy-authorization", "Basic x"),
                ("x-api-key", "k"),
                ("x-custom", "kept"),
            ] {
                headers.insert(name, value.parse().unwrap());
            }
            Request {
                method: Method::GET,
                url,
                headers,
                body: None,
            }
        };

        send(
            with_credentials(origin.url("/cross")),
            &opts(Redirect::Follow),
        )
        .await
        .unwrap();
        other.with(0, |req| {
            for name in [
                "authorization",
                "cookie",
                "proxy-authorization",
                "x-api-key",
            ] {
                assert!(
                    !req.has_header(name),
                    "{name} crossed origins:\n{}",
                    req.head
                );
            }
            assert!(req.has_header("x-custom"));
        });

        send(
            with_credentials(origin.url("/same")),
            &opts(Redirect::Follow),
        )
        .await
        .unwrap();
        origin.with(2, |req| {
            assert!(req.line().contains(" /landing "), "{}", req.line());
            assert!(
                req.has_header("authorization") && req.has_header("cookie"),
                "{}",
                req.head
            );
        });
    }

    // ---- limits -------------------------------------------------------------------------------

    #[tokio::test]
    async fn response_over_the_cap_fails_with_and_without_content_length() {
        let _serial = loopback(true).await;
        let options = Options {
            max_response_bytes: 100,
            ..opts(Redirect::Manual)
        };
        let server = serve(|req, _| {
            if req.line().contains(" /length ") {
                reply("200 OK", &[("X-Marker", "yes")], &"a".repeat(101))
            } else if req.line().contains(" /chunked ") {
                chunked(101)
            } else if req.line().contains(" /exact ") {
                reply("200 OK", &[], &"a".repeat(100))
            } else {
                chunked(100)
            }
        })
        .await;
        for path in ["/length", "/chunked"] {
            match send(get(&server.url(path)), &options).await {
                Err(Error::BodyTooLarge { status, headers }) => {
                    assert_eq!(status, 200, "{path}");
                    assert_eq!(
                        headers.contains_key("x-marker"),
                        path == "/length",
                        "{path}"
                    );
                }
                other => panic!(
                    "{path}: expected BodyTooLarge, got {:?}",
                    other.map(|r| r.status)
                ),
            }
        }
        for path in ["/exact", "/exact-chunked"] {
            let res = send(get(&server.url(path)), &options).await.unwrap();
            assert_eq!(res.body.len(), 100, "{path}");
        }
    }

    #[tokio::test]
    async fn request_body_over_the_cap_is_refused_before_connecting() {
        let _serial = loopback(true).await;
        let server = serve(|_, _| reply("200 OK", &[], "")).await;
        let options = Options {
            max_request_bytes: 4,
            ..opts(Redirect::Follow)
        };
        let mut request = get(&server.url("/"));
        request.method = Method::POST;
        request.body = Some(b"12345".to_vec());
        assert_eq!(
            err_of(request, &options).await,
            "fetch: request body exceeds the limit of 4 bytes"
        );
        assert_eq!(server.hits(), 0);
        let mut request = get(&server.url("/"));
        request.method = Method::POST;
        request.body = Some(b"1234".to_vec());
        assert_eq!(send(request, &options).await.unwrap().status, 200);
    }

    #[tokio::test]
    async fn deadline_covers_every_hop() {
        let _serial = loopback(true).await;
        // Each hop is well inside the deadline; together they are not.
        let server = serve(|_, _| {
            let mut answer = redirect("302 Found", "/again");
            answer.delay = Duration::from_millis(250);
            answer
        })
        .await;
        let options = Options {
            deadline: Duration::from_millis(700),
            ..opts(Redirect::Follow)
        };
        let started = Instant::now();
        assert_eq!(
            err_of(get(&server.url("/")), &options).await,
            "fetch: timed out"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        // Wall-clock based: a loaded runner may get through fewer hops, but never more than the deadline allows.
        assert!((1..=4).contains(&server.hits()), "{}", server.hits());
    }

    #[tokio::test]
    async fn deadline_covers_the_body_read() {
        let _serial = loopback(true).await;
        // Announces 10 bytes, sends 5 and then goes quiet.
        let server = serve(|_, _| {
            let text = String::from_utf8(reply("200 OK", &[], "hello").bytes)
                .unwrap()
                .replace("Content-Length: 5", "Content-Length: 10");
            Reply {
                bytes: text.into_bytes(),
                delay: Duration::ZERO,
                hold: Duration::from_secs(10),
            }
        })
        .await;
        let options = Options {
            deadline: Duration::from_millis(500),
            ..opts(Redirect::Manual)
        };
        let started = Instant::now();
        assert_eq!(
            err_of(get(&server.url("/")), &options).await,
            "fetch: timed out"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn oversized_response_headers_are_refused() {
        let _serial = loopback(true).await;
        let big = "a".repeat(MAX_FETCH_HEADER_BYTES + 1);
        let server = serve(move |_, _| reply("200 OK", &[("X-Big", &big)], "")).await;
        let err = err_of(get(&server.url("/")), &opts(Redirect::Manual)).await;
        assert_eq!(err, "fetch: response headers too large");
    }

    // ---- what is refused up front -------------------------------------------------------------

    #[tokio::test]
    async fn bad_urls_methods_and_loopback_are_refused() {
        let _serial = loopback(false).await;
        let denied = crate::netguard::DENIED;
        let no_credentials = "fetch: urls with credentials are not allowed";
        for (url, expected) in [
            ("file:///etc/passwd", "fetch: only http and https"),
            ("ftp://example.com/", "fetch: only http and https"),
            ("data:text/plain,hi", "fetch: only http and https"),
            ("http://user:pw@example.com/", no_credentials),
            ("http://user@example.com/", no_credentials),
            ("not a url", "invalid url"),
            ("http://127.0.0.1:9/", denied),
            // Other spellings of the same loopback address: with loopback off, none gets through.
            ("http://2130706433:1/", denied),
            ("http://127.1:9/", denied),
            ("http://localhost:9/", denied),
            ("http://[::1]:9/", denied),
            ("http://[fd00:ec2::254]/", denied),
            ("http://no-such-host.invalid/", crate::netguard::UNREACHABLE),
        ] {
            let err = err_of(get(url), &opts(Redirect::Follow)).await;
            assert_eq!(err, expected, "{url}");
        }
        // CONNECT, TRACE and TRACK in any letter case (an extension method keeps the case it was given).
        for name in ["CONNECT", "connect", "TRACE", "Trace", "TRACK", "track"] {
            let mut request = get("http://8.8.8.8/");
            request.method = Method::from_bytes(name.as_bytes()).unwrap();
            assert_eq!(
                err_of(request, &opts(Redirect::Follow)).await,
                "fetch: method not allowed",
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn url_credentials_become_a_basic_authorization_header() {
        let _serial = loopback(true).await;
        let server = serve(|_, _| reply("200 OK", &[], "")).await;
        let options = Options {
            url_credentials: UrlCredentials::BasicAuth,
            ..opts(Redirect::Manual)
        };
        let at = |userinfo: &str| format!("http://{userinfo}@127.0.0.1:{}/x", server.port);

        send(get(&at("u:p")), &options).await.unwrap();
        server.with(0, |req| {
            assert_eq!(req.header("authorization"), Some("Basic dTpw"), "{}", req.head);
            assert!(req.line().starts_with("GET /x "), "{}", req.line());
            assert!(!req.head.contains("u:p@"), "{}", req.head);
        });

        // Percent-encoded user and password are decoded first.
        send(get(&at("us%40er:p%3Aw%2F")), &options).await.unwrap();
        let expected = base64::engine::general_purpose::STANDARD.encode("us@er:p:w/");
        server.with(1, |req| {
            assert_eq!(req.header("authorization"), Some(format!("Basic {expected}").as_str()));
        });

        // No password: `user:`.
        send(get(&at("token")), &options).await.unwrap();
        server.with(2, |req| {
            assert_eq!(req.header("authorization"), Some("Basic dG9rZW46"));
        });

        // An Authorization the caller set is kept.
        let mut request = get(&at("u:p"));
        request.headers.insert("authorization", "Bearer mine".parse().unwrap());
        send(request, &options).await.unwrap();
        server.with(3, |req| assert_eq!(req.header("authorization"), Some("Bearer mine")));

        // The default (the future web `fetch`) refuses credentials in the URL, before connecting.
        let err = err_of(get(&at("u:p")), &opts(Redirect::Manual)).await;
        assert_eq!(err, "fetch: urls with credentials are not allowed");
        assert_eq!(server.hits(), 4);
    }

    #[tokio::test]
    async fn framing_and_hop_by_hop_headers_from_the_caller_are_dropped() {
        let _serial = loopback(true).await;
        let server = serve(|_, _| reply("200 OK", &[], "")).await;
        let mut request = get(&server.url("/"));
        request.method = Method::POST;
        request.body = Some(b"abc".to_vec());
        for (name, value) in [
            ("content-length", "999"),
            ("transfer-encoding", "chunked"),
            ("connection", "upgrade"),
            ("upgrade", "websocket"),
            ("te", "trailers"),
            ("keep-alive", "timeout=5"),
            ("expect", "100-continue"),
            ("trailer", "x-sum"),
            ("proxy-authorization", "Basic eDp5"),
            ("proxy-connection", "keep-alive"),
            ("x-kept", "yes"),
        ] {
            request.headers.insert(name, value.parse().unwrap());
        }
        send(request, &opts(Redirect::Manual)).await.unwrap();
        server.with(0, |req| {
            assert_eq!(req.header("content-length"), Some("3"), "{}", req.head);
            assert_eq!(req.body, b"abc");
            for name in ["transfer-encoding", "upgrade", "te", "keep-alive", "expect", "trailer"] {
                assert!(!req.has_header(name), "{name} was sent:\n{}", req.head);
            }
            assert!(!req.head.to_ascii_lowercase().contains("proxy-"), "{}", req.head);
            assert!(!req.head.to_ascii_lowercase().contains("connection: upgrade"), "{}", req.head);
            assert_eq!(req.header("x-kept"), Some("yes"));
        });
    }

    /// If the pin ever missed, the lookup must fail, not fall back to the system resolver.
    #[tokio::test]
    async fn a_host_without_a_pin_is_never_looked_up() {
        // Pinned for one name; the request is for another.
        let client = pinned_client("pinned-only.invalid", "127.0.0.1:9".parse().unwrap()).unwrap();
        let err = client
            .get("http://localhost:9/")
            .send()
            .await
            .expect_err("no lookup may happen for an unpinned host");
        assert!(err.is_connect(), "{err}");
        assert!(format!("{err:?}").contains("unpinned lookup refused"), "{err:?}");
    }

    #[tokio::test]
    async fn host_header_comes_from_the_url() {
        let _serial = loopback(true).await;
        let server = serve(|_, _| reply("200 OK", &[], "")).await;
        let mut request = get(&server.url("/"));
        request
            .headers
            .insert("host", "169.254.169.254".parse().unwrap());
        send(request, &opts(Redirect::Manual)).await.unwrap();
        server.with(0, |req| {
            assert!(
                req.head
                    .to_ascii_lowercase()
                    .contains(&format!("\r\nhost: 127.0.0.1:{}\r\n", server.port)),
                "{}",
                req.head
            );
            assert!(!req.head.contains("169.254"), "{}", req.head);
        });
    }

    // ---- client cache -------------------------------------------------------------------------

    /// Building a client costs ~11 ms of CPU (TLS roots, connector): one per fetch was 28% of
    /// the engine's CPU at 50 tenants. The same (host, pinned IP) reuses its client; another IP gets another.
    #[test]
    fn client_reused_by_host_and_ip() {
        // Hosts unique to this test: another test that fetches does not touch these keys.
        let a: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let b: SocketAddr = "127.0.0.2:9000".parse().unwrap();
        assert!(!client_cached("cache-test.invalid", a));
        pinned_client("cache-test.invalid", a).unwrap();
        assert!(
            client_cached("cache-test.invalid", a),
            "same host and IP: cached"
        );
        assert!(
            !client_cached("cache-test.invalid", b),
            "different pinned IP: different key"
        );
        pinned_client("cache-test.invalid", b).unwrap();
        assert!(client_cached("cache-test.invalid", b));
        assert!(
            !client_cached("cache-test-2.invalid", a),
            "different host: different key"
        );
        assert!(client_builds() >= 2);
    }
}
