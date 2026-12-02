//! SSRF guard for outbound requests from user code (`crate::outbound`): it resolves the host once,
//! rejects internal addresses (private, loopback, link-local such as 169.254.169.254, local IPv6,
//! IPv4-mapped IPv6, special-purpose ranges) and pins the connection to the already-checked IP, so a
//! DNS change between the check and the connect cannot sneak in an internal IP.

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
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 192.88.99.0/24, deprecated 6to4 relay anycast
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
        // 2001::/23, IETF protocol assignments: Teredo (2001::/32), benchmarking (2001:2::/48),
        // ORCHID (2001:10::/28), ORCHIDv2 (2001:20::/28) and the rest of the block.
        || (s[0] == 0x2001 && s[1] < 0x0200)
        || (s[0] == 0x3fff && s[1] < 0x1000) // 3fff::/20 documentation
        || s[..4] == [0x0100, 0, 0, 0] // 100::/64 discard-only
        || s[0] == 0x5f00 // 5f00::/16 SRv6 SIDs
}

pub fn blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => blocked_v6(v6),
    }
}

/// `localhost` and `*.localhost` (RFC 6761) are loopback by definition: refuse them by name so the
/// answer never depends on what the OS resolver or /etc/hosts says. Case and a trailing dot are ignored.
fn is_localhost_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost")
}

/// A destination that passed `check`: connect to `addr`, and use `host` (as the URL parser wrote it)
/// as the key that pins the connection to it.
#[derive(Debug, PartialEq, Eq)]
pub struct Checked {
    pub host: String,
    pub addr: SocketAddr,
}

/// Shown for a literal address or `localhost` that is internal.
pub(crate) const DENIED: &str = "fetch: destination not allowed (internal network)";
/// One message for a name that does not resolve and for one that resolves to an internal address, so
/// the answer cannot be used to find out which internal names exist.
pub(crate) const UNREACHABLE: &str = "fetch: could not resolve the host or it is not allowed";

/// Validates the URL's destination and returns the checked address to pin the connection to.
/// Credentials in the URL are not looked at here: the caller decides what to do with them.
///
/// The URL parser has already normalised IP literals (`127.1`, `0x7f.1`, `2130706433`, `0`, a trailing
/// dot, bracketed IPv6) into their canonical text, so a literal is checked as an address and never
/// resolved; a name is resolved once here and the caller connects to the returned address, not to the name.
pub async fn check(url: &reqwest::Url) -> Result<Checked, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("fetch: only http and https".into());
    }
    let host = url.host_str().ok_or("url without a host")?;
    let port = url.port_or_known_default().ok_or("url without a port")?;
    let checked = |addr| Ok(Checked { host: host.to_string(), addr });
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = literal.parse::<IpAddr>() {
        return if blocked(ip) { Err(DENIED.into()) } else { checked(SocketAddr::new(ip, port)) };
    }
    if !ALLOW_LOOPBACK.load(Ordering::SeqCst) && is_localhost_name(host) {
        return Err(DENIED.into());
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| UNREACHABLE.to_string())?
        .collect();
    // If any address is internal, reject the whole thing: never pick "the good one" out of a mix.
    if addrs.is_empty() || addrs.iter().any(|a| blocked(a.ip())) {
        return Err(UNREACHABLE.into());
    }
    checked(addrs[0])
}

/// Serialises the unit tests that depend on the process-global loopback switch.
#[cfg(test)]
pub(crate) static LOOPBACK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(url: &str) -> reqwest::Url {
        reqwest::Url::parse(url).unwrap()
    }

    #[test]
    fn blocked_ranges() {
        let _serial = LOOPBACK_TEST_LOCK.blocking_lock();
        allow_loopback(false);
        for ip in [
            "169.254.169.254", "10.0.0.1", "172.16.0.1", "192.168.1.1", "127.0.0.1", "0.0.0.0", "100.64.0.1",
            "::1", "::", "fd00::1", "fd00:ec2::254", "100.100.100.200", "192.0.0.192", "fe80::1", "::ffff:10.0.0.1", "::ffff:169.254.169.254", "::ffff:127.0.0.1",
            "64:ff9b::a00:1", "64:ff9b:1:a9fe:a9:fe00::", "2002:a00:1::1", "::10.0.0.1", "ff02::1", "224.0.0.1", "255.255.255.255",
            // Special-purpose ranges: discard, IETF assignments (Teredo, benchmarking, ORCHID), documentation, SRv6.
            "100::1", "100::ffff:ffff:ffff:ffff", "2001::1", "2001:2::1", "2001:10::1", "2001:20::1", "2001:1ff::1",
            "2001:db8::1", "3fff::1", "3fff:fff::1", "5f00::1", "192.88.99.1", "198.51.100.7", "203.0.113.9",
            "192.0.2.1", "198.18.0.1", "198.19.255.255",
        ] {
            assert!(blocked(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "8.8.8.8", "1.1.1.1", "2606:4700:4700::1111", "::ffff:8.8.8.8", "2001:200::1", "2001:4860:4860::8888",
            "3fff:1000::1", "100:1::1", "192.88.98.1", "192.88.100.1",
        ] {
            assert!(!blocked(ip.parse().unwrap()), "{ip}");
        }
    }

    /// Every spelling the URL parser turns into an address must end up blocked, with no DNS involved.
    #[tokio::test]
    async fn literal_spellings_are_blocked() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        for url in [
            "http://127.0.0.1/", "http://127.1/", "http://0x7f.1/", "http://2130706433/", "http://0/", "http://0.0.0.0/",
            "http://127.0.0.1./", "http://[::1]/", "http://[::ffff:127.0.0.1]/", "http://[::ffff:7f00:1]/",
            "http://[0:0:0:0:0:ffff:a00:1]/", "http://169.254.169.254/", "http://0xa9fea9fe/", "http://025177524776/",
            "http://[fd00::1]:8080/", "http://[2001:db8::1]/", "http://[100::1]/", "https://10.0.0.5:8443/x",
            "http://0177.0.0.1/", "http://[::127.0.0.1]/", "http://[fd00:ec2::254]/", "http://100.100.100.200/",
            "http://192.0.0.192/",
        ] {
            let err = check(&parse(url)).await.unwrap_err();
            assert_eq!(err, DENIED, "{url}");
        }
        // A public literal passes and is pinned as written, with the URL's port.
        let checked = check(&parse("http://8.8.8.8:8080/")).await.unwrap();
        assert_eq!(checked.addr, "8.8.8.8:8080".parse().unwrap());
        assert_eq!(checked.host, "8.8.8.8");
        let checked = check(&parse("https://[2606:4700:4700::1111]/")).await.unwrap();
        assert_eq!(checked.addr, "[2606:4700:4700::1111]:443".parse().unwrap());
        assert_eq!(checked.host, "[2606:4700:4700::1111]");
    }

    /// `localhost` names are refused by name, before any lookup.
    #[tokio::test]
    async fn localhost_names_are_refused_without_resolving() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        for url in [
            "http://localhost/", "http://LOCALHOST:3000/", "http://localhost./", "http://api.localhost/",
            "http://a.b.Localhost./",
        ] {
            let err = check(&parse(url)).await.unwrap_err();
            assert_eq!(err, DENIED, "{url}");
        }
        // Only the name `localhost` and its subdomains: look-alikes go to the resolver as usual.
        for name in ["notlocalhost", "localhost.example.com", "mylocalhost.com", "example.com"] {
            assert!(!is_localhost_name(name), "{name}");
        }
    }

    #[tokio::test]
    async fn scheme_is_refused_and_credentials_are_left_to_the_caller() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        for url in ["file:///etc/passwd", "ftp://example.com/", "data:text/plain,hi", "ws://example.com/"] {
            let err = check(&parse(url)).await.unwrap_err();
            assert!(err.contains("only http and https"), "{url}: {err}");
        }
        // The guard looks at the destination only: what to do with `user:pw@` is up to `outbound`.
        let checked = check(&parse("http://user:pw@8.8.8.8/")).await.unwrap();
        assert_eq!(checked.addr, "8.8.8.8:80".parse().unwrap());
        let err = check(&parse("http://user:pw@10.0.0.1/")).await.unwrap_err();
        assert_eq!(err, DENIED);
    }

    /// A name that does not resolve gets the same message as one that resolves to an internal address
    /// (both come from `UNREACHABLE`), so the message is no oracle for internal DNS.
    #[tokio::test]
    async fn unresolvable_names_use_the_shared_message() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        // `.invalid` never resolves (RFC 6761).
        let unresolvable = check(&parse("http://no-such-host.invalid/")).await.unwrap_err();
        assert_eq!(unresolvable, UNREACHABLE);
    }

    #[tokio::test]
    async fn loopback_switch_allows_only_loopback() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        assert!(check(&parse("http://127.0.0.1:9/")).await.is_ok());
        assert!(check(&parse("http://[::1]:9/")).await.is_ok());
        assert!(check(&parse("http://10.0.0.5/")).await.is_err());
        assert!(check(&parse("http://169.254.169.254/")).await.is_err());
        allow_loopback(false);
        assert!(check(&parse("http://127.0.0.1:9/")).await.is_err());
    }
}
