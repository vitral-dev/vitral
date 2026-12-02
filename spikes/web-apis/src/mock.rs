//! A tiny HTTP/1.1 mock server on 127.0.0.1 (ephemeral port) for the harness. Blocking std
//! sockets, one thread per connection, keep-alive aware. Records every request it parses.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub enum Reply {
    Full {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Accept the request and never answer; the connection stays open until the client closes it.
    Hang,
    /// `total` zero bytes; with `content_length` they are announced, otherwise sent chunked.
    Bulk { total: usize, content_length: bool },
}

impl Reply {
    pub fn json(body: &str) -> Reply {
        Reply::Full {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
        }
    }
    pub fn text(body: &str) -> Reply {
        Reply::Full {
            status: 200,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: body.as_bytes().to_vec(),
        }
    }
    pub fn redirect(status: u16, location: &str) -> Reply {
        Reply::Full {
            status,
            headers: vec![("location".into(), location.into())],
            body: vec![],
        }
    }
}

pub struct Mock {
    pub addr: SocketAddr,
    pub seen: Arc<Mutex<Vec<Req>>>,
    /// Connections accepted.
    pub conns: Arc<AtomicUsize>,
    /// `Hang` connections the client closed, with the time it took after the request arrived (ms).
    pub hang_closed: Arc<Mutex<Vec<u128>>>,
}

impl Mock {
    /// `handler` gets the request and the server's own address (for absolute redirects).
    pub fn start(handler: impl Fn(&Req, SocketAddr) -> Reply + Send + Sync + 'static) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let mock = Mock {
            addr,
            seen: Arc::default(),
            conns: Arc::default(),
            hang_closed: Arc::default(),
        };
        let (seen, conns, closed) = (
            mock.seen.clone(),
            mock.conns.clone(),
            mock.hang_closed.clone(),
        );
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                conns.fetch_add(1, Ordering::SeqCst);
                let (seen, closed, handler) = (seen.clone(), closed.clone(), handler.clone());
                std::thread::spawn(move || serve(stream, addr, seen, closed, &*handler));
            }
        });
        mock
    }

    pub fn requests(&self) -> Vec<Req> {
        self.seen.lock().expect("lock").clone()
    }
}

fn serve(
    mut s: TcpStream,
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Req>>>,
    closed: Arc<Mutex<Vec<u128>>>,
    handler: &(dyn Fn(&Req, SocketAddr) -> Reply + Send + Sync),
) {
    let mut buf = Vec::new();
    loop {
        let Some(req) = read_request(&mut s, &mut buf) else {
            return;
        };
        seen.lock().expect("lock").push(req.clone());
        let ok = match handler(&req, addr) {
            Reply::Full {
                status,
                headers,
                body,
            } => {
                let mut head = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\n", body.len());
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                s.write_all(head.as_bytes())
                    .and_then(|_| s.write_all(&body))
                    .is_ok()
            }
            Reply::Hang => {
                let started = Instant::now();
                let mut one = [0u8; 1];
                let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
                // The client sends nothing more; EOF or a reset means it closed the socket.
                let n = s.read(&mut one).unwrap_or(0);
                if n == 0 {
                    closed
                        .lock()
                        .expect("lock")
                        .push(started.elapsed().as_millis());
                }
                return;
            }
            Reply::Bulk {
                total,
                content_length,
            } => {
                let head = if content_length {
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {total}\r\ncontent-type: application/octet-stream\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ncontent-type: application/octet-stream\r\n\r\n".to_string()
                };
                let mut ok = s.write_all(head.as_bytes()).is_ok();
                let chunk = vec![0u8; 16 * 1024];
                let mut sent = 0;
                while ok && sent < total {
                    let n = chunk.len().min(total - sent);
                    ok = if content_length {
                        s.write_all(&chunk[..n]).is_ok()
                    } else {
                        s.write_all(format!("{n:x}\r\n").as_bytes())
                            .and_then(|_| s.write_all(&chunk[..n]))
                            .and_then(|_| s.write_all(b"\r\n"))
                            .is_ok()
                    };
                    sent += n;
                }
                if ok && !content_length {
                    ok = s.write_all(b"0\r\n\r\n").is_ok();
                }
                ok
            }
        };
        if !ok {
            let _ = s.shutdown(Shutdown::Both);
            return;
        }
    }
}

/// Reads one request (headers + content-length or chunked body). `None` on EOF/error.
fn read_request(s: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Req> {
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    buf.drain(..head_end + 4);
    let get = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let mut body = Vec::new();
    if get("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        loop {
            let line_end = loop {
                if let Some(i) = buf.windows(2).position(|w| w == b"\r\n") {
                    break i;
                }
                let n = s.read(&mut tmp).ok()?;
                if n == 0 {
                    return None;
                }
                buf.extend_from_slice(&tmp[..n]);
            };
            let size =
                usize::from_str_radix(String::from_utf8_lossy(&buf[..line_end]).trim(), 16).ok()?;
            buf.drain(..line_end + 2);
            while buf.len() < size + 2 {
                let n = s.read(&mut tmp).ok()?;
                if n == 0 {
                    return None;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            body.extend_from_slice(&buf[..size]);
            buf.drain(..size + 2);
            if size == 0 {
                break;
            }
        }
    } else if let Some(len) = get("content-length").and_then(|v| v.parse::<usize>().ok()) {
        while buf.len() < len {
            let n = s.read(&mut tmp).ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        body = buf.drain(..len).collect();
    }
    Some(Req {
        method,
        path,
        headers,
        body,
    })
}
