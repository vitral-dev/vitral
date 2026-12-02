//! Outbound guard for the web tier's `fetch`.
//!
//! The address rules are the pure functions of the engine's `src/netguard.rs`, copied here
//! (same repository, same licence) so the spike stays standalone. What differs is where they run:
//!
//! * hostnames: `GuardResolver` is installed as `deno_fetch::Options::resolver`. `deno_fetch`'s
//!   `PermissionedHttpConnector` calls it once per connection, checks the result against the
//!   permissions container, then hands the *same* address list to the TCP connector (no second
//!   DNS query), so the connection is pinned to what was checked. The resolver rejects the whole
//!   answer if any address is internal.
//! * IP literals: `deno_fetch` never calls the resolver for them, so `request_hook`
//!   (`Options::request_builder_hook`) applies the same rules to the literal. Redirects are
//!   followed in JS (`26_fetch.js`), each hop is a new `op_fetch`, so every hop re-enters both.
//! * environment proxies: `deno_fetch` reads `*_PROXY` unconditionally when it builds its client
//!   and has no option to turn that off, so `sanitize_proxy_env` removes them before that.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use deno_error::JsErrorBox;
use deno_fetch::ReqBody;
use deno_fetch::dns::{Resolve, Resolver, Resolving};
use deno_permissions::{
    PermissionsContainer, PermissionsOptions, RuntimePermissionDescriptorParser,
};
use hyper_util::client::legacy::connect::dns::Name;

// ---- copied from src/netguard.rs (pure functions) ------------------------------------

static ALLOW_LOOPBACK: AtomicBool = AtomicBool::new(false);

/// Only for tests: lets 127.0.0.0/8 and ::1 through (nothing else).
pub fn allow_loopback(allow: bool) {
    ALLOW_LOOPBACK.store(allow, Ordering::SeqCst);
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() {
        return !ALLOW_LOOPBACK.load(Ordering::SeqCst);
    }
    let o = ip.octets();
    ip.is_unspecified()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15
        || o[0] >= 240
}

fn blocked_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() {
        return !ALLOW_LOOPBACK.load(Ordering::SeqCst);
    }
    if let Some(v4) = ip.to_ipv4_mapped() {
        return blocked_v4(v4);
    }
    let s = ip.segments();
    // ::a.b.c.d (compatible), 64:ff9b::/96 (NAT64): the IPv4 address sits in the last 32 bits.
    if (s[..6] == [0, 0, 0, 0, 0, 0]) || (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0])
    {
        return blocked_v4(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            s[6] as u8,
            (s[7] >> 8) as u8,
            s[7] as u8,
        ));
    }
    // 6to4 2002:AABB:CCDD::/48 carries the IPv4 address in segments 1 and 2.
    if s[0] == 0x2002 {
        return blocked_v4(Ipv4Addr::new(
            (s[1] >> 8) as u8,
            s[1] as u8,
            (s[2] >> 8) as u8,
            s[2] as u8,
        ));
    }
    ip.is_unspecified()
        || ip.is_multicast()
        || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1) // 64:ff9b:1::/48, local-use NAT64
        || (s[0] & 0xfe00) == 0xfc00 // fc00::/7
        || (s[0] & 0xffc0) == 0xfe80 // fe80::/10
        || (s[0] & 0xffc0) == 0xfec0 // fec0::/10 (site-local)
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x2001 && s[1] == 0) // Teredo
}

pub fn blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => blocked_v6(v6),
    }
}

// ---- spike-specific glue --------------------------------------------------------------

pub const DENIED: &str = "fetch: destination not allowed (internal network)";

/// Name -> addresses. The system implementation uses `getaddrinfo`; tests substitute a fake.
pub trait Lookup: Send + Sync + std::fmt::Debug {
    fn lookup(&self, host: &str) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>>;
}

#[derive(Debug)]
pub struct SystemLookup;

impl Lookup for SystemLookup {
    fn lookup(&self, host: &str) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>> {
        let host = host.to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await?;
            Ok(addrs.map(|a| a.ip()).collect())
        })
    }
}

/// Resolves, rejects the whole answer if any address is internal, otherwise returns it.
/// `loopback_names` is a test switch scoped to specific hostnames (the engine's switch is global).
#[derive(Debug)]
pub struct GuardResolver {
    pub lookup: Arc<dyn Lookup>,
    pub loopback_names: Vec<String>,
}

impl Resolve for GuardResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let lookup = self.lookup.clone();
        let loopback_names = self.loopback_names.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            let ips = lookup.lookup(&host).await?;
            if ips.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "fetch: could not resolve the host",
                ));
            }
            let loopback_ok = loopback_names.contains(&host);
            if ips
                .iter()
                .any(|ip| !(loopback_ok && ip.is_loopback()) && blocked(*ip))
            {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, DENIED));
            }
            let addrs: Vec<SocketAddr> = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
            Ok(addrs.into_iter())
        })
    }
}

/// `Options::request_builder_hook`: runs for every `op_fetch`, i.e. for every redirect hop.
pub fn request_hook(req: &mut http::Request<ReqBody>) -> Result<(), JsErrorBox> {
    let uri = req.uri();
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(JsErrorBox::type_error("fetch: only http and https"));
    }
    let host = uri
        .host()
        .ok_or_else(|| JsErrorBox::type_error("url without a host"))?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>()
        && blocked(ip)
    {
        return Err(JsErrorBox::type_error(DENIED));
    }
    Ok(())
}

pub fn fetch_options(lookup: Arc<dyn Lookup>, loopback_names: Vec<String>) -> deno_fetch::Options {
    deno_fetch::Options {
        user_agent: "vitral-web".into(),
        resolver: Resolver::custom(Arc::new(GuardResolver {
            lookup,
            loopback_names,
        })),
        request_builder_hook: Some(request_hook),
        ..Default::default()
    }
}

/// The permissions container `op_fetch` requires in `OpState`: network only, no fs/env/run/ffi.
pub fn permissions() -> PermissionsContainer {
    let parser = Arc::new(RuntimePermissionDescriptorParser::new(
        sys_traits::impls::RealSys,
    ));
    let perms = deno_permissions::Permissions::from_options(
        parser.as_ref(),
        &PermissionsOptions {
            allow_net: Some(vec![]),
            ..Default::default()
        },
    )
    .expect("permissions");
    PermissionsContainer::new(parser, perms)
}

/// `deno_fetch` honours these unconditionally (`proxy::from_env`).
const PROXY_VARS: [&str; 8] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Removes the proxy variables, which also disables any proxy an operator configured through them.
/// `main` calls it first thing, before the V8 platform or a tokio runtime exists. The `guard`
/// subcommand calls it again mid-run, when other threads are alive (see the comment there).
pub fn sanitize_proxy_env() {
    for k in PROXY_VARS {
        // SAFETY: `remove_var` is unsound if another thread reads the environment concurrently. From
        // `main` no other thread exists yet. The second, mid-run call in `guard` accepts that risk.
        unsafe { std::env::remove_var(k) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_ranges() {
        for ip in [
            "169.254.169.254",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "0.0.0.0",
            "100.64.0.1",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1:a9fe:a9:fe00::",
            "2002:a00:1::1",
            "::10.0.0.1",
            "ff02::1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            assert!(blocked(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(!blocked(ip.parse().unwrap()), "{ip}");
        }
    }
}
