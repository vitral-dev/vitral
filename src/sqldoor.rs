//! SQL door: a TLS proxy from the network to Postgres, only for SQL readers.
//!
//! `vitral sql-door` listens on its own port (6432 by default). Postgres itself stays unpublished.
//! For each connection:
//!
//! 1. It requires TLS: it answers `S` to `SSLRequest` and cuts a cleartext startup, a `CancelRequest`, and
//!    anything else. It answers `N` to a `GSSENCRequest`.
//! 2. It reads only the startup message (`user`, `database`). It does not see the password: SCRAM
//!    authentication passes end to end between the client and Postgres.
//! 3. It looks up the role in the shared catalog (`pg_roles` and its comment, written by
//!    `sqlread::create_reader`) and lets it through only if:
//!    - the comment is a reader comment (`vitral-sql-reader {"db","ips"}`) and its `db` is the requested database;
//!    - the role is named `<database>_…`, can log in, and has no extra attributes (superuser,
//!      CREATEROLE, CREATEDB, REPLICATION, BYPASSRLS);
//!    - the connecting IP is in one of its networks;
//!    - the startup does not request replication.
//!
//!    Otherwise it answers `access denied` (28000), always with the same text, and logs the reason.
//! 4. It opens the connection to Postgres on the internal network, forwards the same startup message, and copies
//!    bytes in both directions until one side closes.
//!
//! See `docs/operations/sql-read.md` ("The SQL door").

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::sqlread::DOOR_COMMENT_PREFIX;

const SSL_REQUEST: u32 = 80_877_103;
const GSSENC_REQUEST: u32 = 80_877_104;
const CANCEL_REQUEST: u32 = 80_877_102;
/// A longer startup message does not come from a normal client.
const MAX_STARTUP: usize = 10_000;
/// The text of every denial: it does not say whether the role exists or why it was rejected.
const DENIED: &str = "access denied";

#[derive(Debug, Clone)]
pub struct DoorConfig {
    pub listen: SocketAddr,
    /// Postgres `host:port` on the internal network.
    pub upstream: String,
    /// URL the door uses to read `pg_roles` (a role with no privileges, on the `postgres` database).
    pub catalog_url: String,
    pub cert_path: std::path::PathBuf,
    pub key_path: std::path::PathBuf,
    pub max_connections: usize,
    /// Deadline for reaching the startup message (TLS included).
    pub startup_timeout: Duration,
    /// How long what was read about a role stays valid (both allowed and denied).
    pub cache_ttl: Duration,
}

impl DoorConfig {
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let need = |name: &str| var(name).ok_or_else(|| format!("missing {name}"));
        let listen = var("VITRAL_SQL_DOOR_LISTEN")
            .unwrap_or_else(|| "0.0.0.0:6432".into())
            .parse()
            .map_err(|_| "invalid VITRAL_SQL_DOOR_LISTEN".to_string())?;
        Ok(Self {
            listen,
            upstream: need("VITRAL_SQL_DOOR_UPSTREAM")?,
            catalog_url: need("VITRAL_SQL_DOOR_CATALOG_URL")?,
            cert_path: need("VITRAL_SQL_DOOR_TLS_CERT")?.into(),
            key_path: need("VITRAL_SQL_DOOR_TLS_KEY")?.into(),
            max_connections: crate::limits::env_usize("VITRAL_SQL_DOOR_MAX_CONNECTIONS", 200).clamp(1, 10_000),
            startup_timeout: Duration::from_secs(10),
            cache_ttl: Duration::from_secs(15),
        })
    }
}

/// What the catalog says about a role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleInfo {
    pub comment: Option<String>,
    pub can_login: bool,
    /// Superuser, CREATEROLE, CREATEDB, REPLICATION, or BYPASSRLS.
    pub elevated: bool,
}

/// Why it was rejected (for the log only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Deny {
    NoRole,
    NotReader,
    WrongDatabase,
    NameMismatch,
    Elevated,
    NoLogin,
    IpNotAllowed,
    Replication,
}

#[derive(serde::Deserialize)]
struct ReaderComment {
    db: String,
    ips: Vec<String>,
}

/// An IPv4 address written inside IPv6 (`::ffff:1.2.3.4`, what a dual-stack socket yields) is
/// compared as IPv4.
fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// The decision, with no network or database.
pub fn decide(role: &str, database: &str, info: Option<&RoleInfo>, peer: IpAddr) -> Result<(), Deny> {
    let info = info.ok_or(Deny::NoRole)?;
    let comment: ReaderComment = info
        .comment
        .as_deref()
        .and_then(|c| c.strip_prefix(DOOR_COMMENT_PREFIX))
        .and_then(|json| serde_json::from_str(json).ok())
        .ok_or(Deny::NotReader)?;
    if comment.db != database {
        return Err(Deny::WrongDatabase);
    }
    // `sqlread::role_name` sets the name: a role for another database never starts like this.
    if !role.strip_prefix(database).is_some_and(|rest| rest.starts_with('_') && rest.len() > 1) {
        return Err(Deny::NameMismatch);
    }
    if info.elevated {
        return Err(Deny::Elevated);
    }
    if !info.can_login {
        return Err(Deny::NoLogin);
    }
    let peer = canonical_ip(peer);
    let allowed = comment
        .ips
        .iter()
        .filter_map(|net| net.parse::<ipnet::IpNet>().ok())
        .any(|net| net.contains(&peer));
    if allowed { Ok(()) } else { Err(Deny::IpNotAllowed) }
}

/// The startup message: protocol version and parameters, with no repeated keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Startup {
    pub code: u32,
    pub params: Vec<(String, String)>,
}

impl Startup {
    /// The packet forwarded to Postgres, built only from what the door checked
    /// (no leftover bytes from the original).
    pub fn encode(&self) -> Vec<u8> {
        let mut body = self.code.to_be_bytes().to_vec();
        for (key, value) in &self.params {
            body.extend_from_slice(key.as_bytes());
            body.push(0);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut out = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&body);
        out
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// `None` if every parameter is on the list. Otherwise, the name of the first one that is not.
    pub fn forbidden_param(&self) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| !startup_param_allowed(key))
            .map(|(key, _)| key.as_str())
    }
}

/// Startup parameters the door forwards. Postgres treats any other one (including `options` and
/// `_pq_.*`) as a `SET`; the reader must not be able to turn off its limits that way.
const STARTUP_PARAMS: &[&str] = &[
    "user",
    "database",
    "application_name",
    "client_encoding",
    "datestyle",
    "timezone",
    "extra_float_digits",
    "intervalstyle",
    "search_path",
];

pub fn startup_param_allowed(name: &str) -> bool {
    STARTUP_PARAMS.iter().any(|allowed| allowed.eq_ignore_ascii_case(name))
}

pub fn forbidden_startup_message(param: &str) -> String {
    format!("startup parameter not allowed: {param}")
}

/// The first thing a client sends.
#[derive(Debug, PartialEq, Eq)]
pub enum First {
    Ssl,
    Gssenc,
    Cancel,
    Startup(Startup),
}

/// Reads an untyped packet (4-byte length and body), like the startup ones.
async fn read_initial<S: AsyncRead + Unpin>(stream: &mut S) -> Result<First, String> {
    let len = stream.read_u32().await.map_err(|err| err.to_string())? as usize;
    if !(8..=MAX_STARTUP).contains(&len) {
        return Err(format!("invalid startup length: {len}"));
    }
    let mut body = vec![0u8; len - 4];
    stream.read_exact(&mut body).await.map_err(|err| err.to_string())?;
    let mut raw = (len as u32).to_be_bytes().to_vec();
    raw.extend_from_slice(&body);
    parse_initial(&raw)
}

/// `raw` is the whole packet (length included).
pub fn parse_initial(raw: &[u8]) -> Result<First, String> {
    if raw.len() < 8 {
        return Err("short packet".into());
    }
    let code = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    match code {
        SSL_REQUEST => Ok(First::Ssl),
        GSSENC_REQUEST => Ok(First::Gssenc),
        CANCEL_REQUEST => Ok(First::Cancel),
        // Protocol 3.x (3.0, and 3.2 from PG18): major version 3.
        _ if code >> 16 == 3 => {
            let mut params = Vec::new();
            let mut fields = raw[8..].split(|b| *b == 0);
            loop {
                let key = fields.next().ok_or("unterminated startup")?;
                if key.is_empty() {
                    break;
                }
                let value = fields.next().ok_or("parameter without a value")?;
                let key = String::from_utf8(key.to_vec()).map_err(|_| "parameter is not UTF-8")?;
                let value = String::from_utf8(value.to_vec()).map_err(|_| "value is not UTF-8")?;
                // Postgres keeps the last value of a repeated key and the door
                // checks the first one: any repetition is rejected.
                if params.iter().any(|(k, _)| *k == key) {
                    return Err(format!("repeated parameter: {key}"));
                }
                params.push((key, value));
            }
            Ok(First::Startup(Startup { code, params }))
        }
        _ => Err(format!("unknown startup code: {code}")),
    }
}

/// Postgres `ErrorResponse` with FATAL severity.
pub fn error_response(code: &str, message: &str) -> Vec<u8> {
    let mut fields = Vec::new();
    for (tag, value) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', message)] {
        fields.push(tag);
        fields.extend_from_slice(value.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    let mut out = vec![b'E'];
    out.extend_from_slice(&((fields.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(&fields);
    out
}

fn load_acceptor(cert: &std::path::Path, key: &std::path::Path) -> Result<tokio_native_tls::TlsAcceptor, String> {
    let cert = std::fs::read(cert).map_err(|err| format!("certificate {}: {err}", cert.display()))?;
    let key = std::fs::read(key).map_err(|err| format!("key {}: {err}", key.display()))?;
    let identity = native_tls::Identity::from_pkcs8(&cert, &key)
        .map_err(|err| format!("invalid certificate or key (the key must be PKCS#8): {err}"))?;
    let acceptor = native_tls::TlsAcceptor::builder(identity)
        .min_protocol_version(Some(native_tls::Protocol::Tlsv12))
        .build()
        .map_err(|err| err.to_string())?;
    Ok(tokio_native_tls::TlsAcceptor::from(acceptor))
}

pub struct Door {
    config: DoorConfig,
    tls: RwLock<Arc<tokio_native_tls::TlsAcceptor>>,
    catalog: PgPool,
    permits: Arc<tokio::sync::Semaphore>,
    cache: Mutex<HashMap<String, (Instant, Option<RoleInfo>)>>,
}

impl Door {
    pub async fn new(config: DoorConfig) -> Result<Arc<Self>, String> {
        let tls = load_acceptor(&config.cert_path, &config.key_path)?;
        let catalog = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .connect_lazy(&config.catalog_url)
            .map_err(|err| format!("VITRAL_SQL_DOOR_CATALOG_URL: {err}"))?;
        Ok(Arc::new(Self {
            permits: Arc::new(tokio::sync::Semaphore::new(config.max_connections)),
            config,
            tls: RwLock::new(Arc::new(tls)),
            catalog,
            cache: Mutex::new(HashMap::new()),
        }))
    }

    /// Rereads the certificate (renewal). If that fails, the previous one stays.
    pub fn reload_tls(&self) -> Result<(), String> {
        let tls = load_acceptor(&self.config.cert_path, &self.config.key_path)?;
        if let Ok(mut slot) = self.tls.write() {
            *slot = Arc::new(tls);
        }
        Ok(())
    }

    async fn role_info(&self, role: &str) -> Result<Option<RoleInfo>, String> {
        if let Ok(cache) = self.cache.lock()
            && let Some((at, info)) = cache.get(role)
            && at.elapsed() < self.config.cache_ttl
        {
            return Ok(info.clone());
        }
        let row: Option<(Option<String>, bool, bool)> = sqlx::query_as(
            "SELECT shobj_description(oid, 'pg_authid'), rolcanlogin, \
                    rolsuper OR rolcreaterole OR rolcreatedb OR rolreplication OR rolbypassrls \
               FROM pg_roles WHERE rolname = $1",
        )
        .bind(role)
        .fetch_optional(&self.catalog)
        .await
        .map_err(|err| format!("catalog: {err}"))?;
        let info = row.map(|(comment, can_login, elevated)| RoleInfo { comment, can_login, elevated });
        if let Ok(mut cache) = self.cache.lock() {
            if cache.len() > 10_000 {
                cache.clear();
            }
            cache.insert(role.to_string(), (Instant::now(), info.clone()));
        }
        Ok(info)
    }

    /// Accepts connections until `cancel` changes.
    pub async fn serve(self: Arc<Self>, listener: TcpListener, mut cancel: tokio::sync::watch::Receiver<bool>) {
        let reload = {
            let door = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(300)).await;
                    if let Err(err) = door.reload_tls() {
                        eprintln!("sql-door: certificate not reloaded: {err}");
                    }
                }
            })
        };
        loop {
            let accepted = tokio::select! {
                _ = cancel.changed() => break,
                accepted = listener.accept() => accepted,
            };
            let (tcp, peer) = match accepted {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("sql-door: accept: {err}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Ok(permit) = self.permits.clone().try_acquire_owned() else {
                // No room: cut it off without reading anything.
                drop(tcp);
                continue;
            };
            let door = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(err) = door.handle(tcp, peer).await {
                    eprintln!("sql-door: {peer}: {err}");
                }
            });
        }
        reload.abort();
    }

    async fn handle(&self, mut tcp: TcpStream, peer: SocketAddr) -> Result<(), String> {
        let _ = tcp.set_nodelay(true);
        let timeout = self.config.startup_timeout;
        let (mut tls, startup) = tokio::time::timeout(timeout, async {
            let mut first = read_initial(&mut tcp).await?;
            if first == First::Gssenc {
                tcp.write_all(b"N").await.map_err(|err| err.to_string())?;
                first = read_initial(&mut tcp).await?;
            }
            match first {
                First::Ssl => {}
                First::Startup(_) => {
                    // Same close path as every other denial: the FATAL error is flushed and the
                    // write half is shut down (FIN), so the client reads it before EOF. Then the
                    // read half is drained for a moment: closing a socket with unread bytes sends
                    // RST, and an RST can discard the error before the client reads it.
                    let _ = deny(&mut tcp, "28000", "the SQL door requires TLS (sslmode=require)").await;
                    drain(&mut tcp).await;
                    return Err("startup without TLS".to_string());
                }
                First::Cancel => return Err("cancel request not supported".to_string()),
                First::Gssenc => return Err("repeated GSSENC".to_string()),
            }
            tcp.write_all(b"S").await.map_err(|err| err.to_string())?;
            let acceptor = self.tls.read().map_err(|_| "tls lock poisoned".to_string())?.clone();
            let mut tls = acceptor.accept(tcp).await.map_err(|err| format!("TLS: {err}"))?;
            match read_initial(&mut tls).await? {
                First::Startup(startup) => Ok((tls, startup)),
                _ => Err("expected startup inside TLS".to_string()),
            }
        })
        .await
        .map_err(|_| "slow startup".to_string())??;

        let user = startup.param("user").unwrap_or("").to_string();
        let database = startup.param("database").unwrap_or(&user).to_string();
        if let Some(param) = startup.forbidden_param() {
            let message = forbidden_startup_message(param);
            let _ = deny(&mut tls, "28000", &message).await;
            return Err(format!("{user}@{database}: {message}"));
        }
        let verdict = if startup.param("replication").is_some() {
            Err(Deny::Replication)
        } else if user.is_empty() {
            Err(Deny::NoRole)
        } else {
            match self.role_info(&user).await {
                Ok(info) => decide(&user, &database, info.as_ref(), peer.ip()),
                Err(err) => {
                    let _ = deny(&mut tls, "08006", "SQL door has no catalog").await;
                    return Err(err);
                }
            }
        };
        if let Err(reason) = verdict {
            // A short wait: trying a list of guesses gets expensive.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = deny(&mut tls, "28000", DENIED).await;
            return Err(format!("denied {user}@{database}: {reason:?}"));
        }

        let connect = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&self.config.upstream)).await;
        let mut upstream = match connect {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                let _ = deny(&mut tls, "08006", "database unavailable").await;
                return Err(format!("Postgres: {err}"));
            }
            Err(_) => {
                let _ = deny(&mut tls, "08006", "database unavailable").await;
                return Err("Postgres is not responding".into());
            }
        };
        let _ = upstream.set_nodelay(true);
        upstream.write_all(&startup.encode()).await.map_err(|err| err.to_string())?;
        let _ = tokio::io::copy_bidirectional(&mut tls, &mut upstream).await;
        Ok(())
    }
}

async fn deny<S: AsyncWrite + Unpin>(stream: &mut S, code: &str, message: &str) -> std::io::Result<()> {
    stream.write_all(&error_response(code, message)).await?;
    stream.flush().await?;
    stream.shutdown().await
}

/// Reads and discards what the client still sends, until EOF or for at most one second.
async fn drain<S: AsyncRead + Unpin>(stream: &mut S) {
    let mut buf = [0u8; 1024];
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    })
    .await;
}

/// `vitral sql-door`: runs the door until SIGTERM or Ctrl-C.
pub async fn run_from_env() -> Result<(), String> {
    let config = DoorConfig::from_env()?;
    let listener = TcpListener::bind(config.listen)
        .await
        .map_err(|err| format!("{}: {err}", config.listen))?;
    eprintln!("sql-door on {} → {}", config.listen, config.upstream);
    let door = Door::new(config).await?;
    let (tx, rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(door.serve(listener, rx));
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).map_err(|err| err.to_string())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.ok();
    let _ = tx.send(true);
    let _ = server.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(db: &str, ips: &[&str]) -> RoleInfo {
        RoleInfo {
            comment: Some(crate::sqlread::door_comment(
                db,
                &ips.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )),
            can_login: true,
            elevated: false,
        }
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn lets_through_only_the_reader_of_that_database_from_its_networks() {
        let info = reader("app1", &["203.0.113.0/24", "2001:db8::/32"]);
        assert_eq!(decide("app1_bi", "app1", Some(&info), ip("203.0.113.9")), Ok(()));
        assert_eq!(decide("app1_bi", "app1", Some(&info), ip("::ffff:203.0.113.9")), Ok(()));
        assert_eq!(decide("app1_bi", "app1", Some(&info), ip("2001:db8::1")), Ok(()));
        assert_eq!(decide("app1_bi", "app1", Some(&info), ip("198.51.100.1")), Err(Deny::IpNotAllowed));
        assert_eq!(decide("app1_bi", "app2", Some(&info), ip("203.0.113.9")), Err(Deny::WrongDatabase));
        assert_eq!(decide("app2_bi", "app1", Some(&info), ip("203.0.113.9")), Err(Deny::NameMismatch));
        assert_eq!(decide("app1", "app1", Some(&info), ip("203.0.113.9")), Err(Deny::NameMismatch));
        assert_eq!(decide("app1_", "app1", Some(&info), ip("203.0.113.9")), Err(Deny::NameMismatch));
        assert_eq!(decide("app1_bi", "app1", None, ip("203.0.113.9")), Err(Deny::NoRole));
        let closed = reader("app1", &[]);
        assert_eq!(decide("app1_bi", "app1", Some(&closed), ip("203.0.113.9")), Err(Deny::IpNotAllowed));
        let elevated = RoleInfo { elevated: true, ..info.clone() };
        assert_eq!(decide("app1_bi", "app1", Some(&elevated), ip("203.0.113.9")), Err(Deny::Elevated));
        let nologin = RoleInfo { can_login: false, ..info.clone() };
        assert_eq!(decide("app1_bi", "app1", Some(&nologin), ip("203.0.113.9")), Err(Deny::NoLogin));
        for comment in [None, Some("something else".to_string()), Some(format!("{DOOR_COMMENT_PREFIX}{{broken"))] {
            let other = RoleInfo { comment, ..info.clone() };
            assert_eq!(decide("app1_bi", "app1", Some(&other), ip("203.0.113.9")), Err(Deny::NotReader));
        }
    }

    #[test]
    fn reads_startup() {
        let mut body = 196_608u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0app1_bi\0database\0app1\0\0");
        let mut raw = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(&body);
        let First::Startup(startup) = parse_initial(&raw).unwrap() else { panic!() };
        assert_eq!(startup.param("user"), Some("app1_bi"));
        assert_eq!(startup.param("database"), Some("app1"));
        assert_eq!(startup.encode(), raw);
        let ssl = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
        assert_eq!(parse_initial(&ssl).unwrap(), First::Ssl);
        let mut truncated = raw.clone();
        truncated.truncate(raw.len() - 2);
        assert!(parse_initial(&truncated).is_err());
        assert!(parse_initial(&[0, 0, 0, 8, 0, 9, 0, 0]).is_err());
    }

    #[test]
    fn rejects_repeated_parameters() {
        for params in [
            &b"user\0app1_bi\0database\0app1\0user\0postgres\0\0"[..],
            b"user\0app1_bi\0database\0app1\0database\0postgres\0\0",
            b"user\0app1_bi\0database\0app1\0options\0-c a=1\0options\0-c a=2\0\0",
        ] {
            let mut body = 196_608u32.to_be_bytes().to_vec();
            body.extend_from_slice(params);
            let mut raw = ((body.len() + 4) as u32).to_be_bytes().to_vec();
            raw.extend_from_slice(&body);
            assert!(parse_initial(&raw).unwrap_err().contains("repeated"));
        }
    }

    #[test]
    fn forwarding_carries_no_leftover_bytes() {
        let mut body = 196_608u32.to_be_bytes().to_vec();
        body.extend_from_slice(b"user\0app1_bi\0database\0app1\0\0user\0postgres\0\0");
        let mut raw = ((body.len() + 4) as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(&body);
        let First::Startup(startup) = parse_initial(&raw).unwrap() else { panic!() };
        let sent = startup.encode();
        assert!(!sent.windows(8).any(|w| w == b"postgres"));
        assert_eq!(parse_initial(&sent).unwrap(), First::Startup(startup));
    }

    #[test]
    fn postgres_error_is_well_formed() {
        let e = error_response("28000", "access denied");
        assert_eq!(e[0], b'E');
        let len = u32::from_be_bytes([e[1], e[2], e[3], e[4]]) as usize;
        assert_eq!(len + 1, e.len());
        assert!(e.ends_with(b"access denied\0\0"));
    }

    #[test]
    fn startup_list_accepts_nine_and_rejects_the_rest() {
        for key in [
            "user",
            "database",
            "application_name",
            "client_encoding",
            "DateStyle",
            "TimeZone",
            "extra_float_digits",
            "IntervalStyle",
            "search_path",
            "USER",
            "datestyle",
        ] {
            assert!(startup_param_allowed(key), "{key}");
        }
        for key in ["options", "statement_timeout", "lock_timeout", "idle_in_transaction_session_timeout", "replication", "_pq_.debug"] {
            assert!(!startup_param_allowed(key), "{key}");
        }
        let ok = Startup {
            code: 196_608,
            params: vec![
                ("user".into(), "app1_bi".into()),
                ("database".into(), "app1".into()),
                ("TimeZone".into(), "UTC".into()),
            ],
        };
        assert_eq!(ok.forbidden_param(), None);
        let bad = Startup {
            code: 196_608,
            params: vec![
                ("user".into(), "app1_bi".into()),
                ("options".into(), "-c statement_timeout=0".into()),
            ],
        };
        assert_eq!(bad.forbidden_param(), Some("options"));
        assert!(forbidden_startup_message("options").contains("options"));
        let direct = Startup {
            code: 196_608,
            params: vec![
                ("user".into(), "app1_bi".into()),
                ("statement_timeout".into(), "0".into()),
            ],
        };
        assert_eq!(direct.forbidden_param(), Some("statement_timeout"));
    }
}
