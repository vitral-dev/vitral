//! SSRF guard for `ctx.fetch`: it resolves the host once, rejects internal addresses
//! (private, loopback, link-local such as 169.254.169.254, local IPv6, IPv4-mapped
//! IPv6) and pins the connection to the already-checked IP, so a DNS change between the check and
//! the connect cannot sneak in an internal IP.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};

static ALLOW_LOOPBACK: AtomicBool = AtomicBool::new(false);

/// Only for tests and local development: lets 127.0.0.0/8 and ::1 through (nothing else).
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
    if (s[..6] == [0, 0, 0, 0, 0, 0]) || (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0]) {
        return blocked_v4(Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8));
    }
    // 6to4 2002:AABB:CCDD::/48 carries the IPv4 address in segments 1 and 2.
    if s[0] == 0x2002 {
        return blocked_v4(Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8));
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

/// Validates the URL and returns (host, checked address) to pin the connection to.
pub async fn check(url: &str) -> Result<(String, SocketAddr), String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "invalid url".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("fetch: only http and https".into());
    }
    let host = parsed.host_str().ok_or("url without a host")?.to_string();
    let port = parsed.port_or_known_default().ok_or("url without a port")?;
    let lookup = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((lookup.as_str(), port))
        .await
        .map_err(|_| "fetch: could not resolve the host".to_string())?
        .collect();
    if addrs.is_empty() {
        return Err("fetch: could not resolve the host".into());
    }
    // If any address is internal, reject the whole thing: never pick "the good one" out of a mix.
    if addrs.iter().any(|a| blocked(a.ip())) {
        return Err("fetch: destination not allowed (internal network)".into());
    }
    Ok((host, addrs[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_ranges() {
        for ip in [
            "169.254.169.254", "10.0.0.1", "172.16.0.1", "192.168.1.1", "127.0.0.1", "0.0.0.0", "100.64.0.1",
            "::1", "::", "fd00::1", "fe80::1", "::ffff:10.0.0.1", "::ffff:169.254.169.254", "::ffff:127.0.0.1",
            "64:ff9b::a00:1", "64:ff9b:1:a9fe:a9:fe00::", "2002:a00:1::1", "::10.0.0.1", "ff02::1", "224.0.0.1", "255.255.255.255",
        ] {
            assert!(blocked(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111", "::ffff:8.8.8.8"] {
            assert!(!blocked(ip.parse().unwrap()), "{ip}");
        }
    }
}
