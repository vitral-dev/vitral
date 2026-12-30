//! Auth counters in Postgres (`auth_rate_limits`). It does not use the atomics in `quota`:
//! they have to survive the process and agree across the two processes of a deploy.
//! `consume` and `refund` commit their own transaction. A later failure does not undo them:
//! the failed attempt stays counted and a success refunds it.
//!
//! The subject is an id or an IP. It is not a code, a password, a token, or an email.

use std::net::IpAddr;

use sqlx::PgPool;

/// Bucket lock. 7243001 is indexes, 7243002 crons, 7243003 views, 7243004 keys,
/// 7243005 sessions, 7243006 user creation. This class uses the two-integer form,
/// a separate key space from the `bigint` form those use.
const LOCK_CLASS: i32 = 7_243_007;

/// One batch of the hourly sweep. If rows remain, the next hour continues.
const SWEEP_BATCH: i64 = 5000;

/// Longest window across scopes. The sweep deletes rows whose `window_start` is older than this.
pub const LONGEST_WINDOW_SECS: i64 = 3600;

const UPSERT_SQL: &str = "\
INSERT INTO auth_rate_limits (scope, subject_kind, subject, count, window_start) \
VALUES ($1, $2, $3, 1, now()) \
ON CONFLICT (scope, subject_kind, subject) DO UPDATE SET \
    count = CASE \
        WHEN auth_rate_limits.window_start <= now() - make_interval(secs => $4::double precision) THEN 1 \
        WHEN auth_rate_limits.count >= $5 THEN -1 \
        ELSE auth_rate_limits.count + 1 \
    END, \
    window_start = CASE \
        WHEN auth_rate_limits.window_start <= now() - make_interval(secs => $4::double precision) THEN now() \
        ELSE auth_rate_limits.window_start \
    END \
RETURNING \
    count, \
    GREATEST(1, CEIL(EXTRACT(EPOCH FROM ( \
        window_start + make_interval(secs => $4::double precision) - now() \
    )))::bigint) AS retry_after";

/// `count = -1` in the RETURNING clause signals that the bucket was already full.
/// The same transaction sets the counter back to the cap before the commit. It never increments
/// past the cap and is not `DO NOTHING`: the conflict either bumps the counter or resets it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub window_secs: i64,
    pub max_ip: i32,
    pub max_account: i32,
}

impl Policy {
    pub const fn max_for(self, kind: SubjectKind) -> i32 {
        match kind {
            SubjectKind::Ip => self.max_ip,
            SubjectKind::Account => self.max_account,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    SignIn,
    SignUp,
    Recovery,
    Verification,
    Otp,
    Totp,
    Oauth,
    /// Every `start` counts. The callback (`Oauth`) does not spend it.
    OauthStart,
    /// Passkey registration, authentication and management.
    Passkey,
}

impl Scope {
    pub const ALL: [Scope; 9] = [
        Scope::SignIn,
        Scope::SignUp,
        Scope::Recovery,
        Scope::Verification,
        Scope::Otp,
        Scope::Totp,
        Scope::Oauth,
        Scope::OauthStart,
        Scope::Passkey,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SignIn => "sign_in",
            Self::SignUp => "sign_up",
            Self::Recovery => "recovery",
            Self::Verification => "verification",
            Self::Otp => "otp",
            Self::Totp => "totp",
            Self::Oauth => "oauth",
            Self::OauthStart => "oauth_start",
            Self::Passkey => "passkey",
        }
    }

    /// Window and caps. The sign-in account cap follows the credentials default
    /// (10 failures per hour): a success refunds the attempt, so the cap counts failures.
    pub const fn policy(self) -> Policy {
        match self {
            Self::SignIn => Policy { window_secs: 3600, max_ip: 30, max_account: 10 },
            Self::SignUp => Policy { window_secs: 3600, max_ip: 10, max_account: 5 },
            Self::Recovery => Policy { window_secs: 3600, max_ip: 10, max_account: 5 },
            Self::Verification => Policy { window_secs: 3600, max_ip: 20, max_account: 10 },
            Self::Otp => Policy { window_secs: 900, max_ip: 10, max_account: 5 },
            Self::Totp => Policy { window_secs: 900, max_ip: 10, max_account: 5 },
            // The callback refunds the attempt only when it issues tokens. The cap counts failures.
            Self::Oauth => Policy { window_secs: 3600, max_ip: 30, max_account: 10 },
            // Every start counts and is never refunded. The IP cap is higher than `oauth`'s:
            // a NAT shares the address, and the callback does not spend this bucket.
            // `start` does not spend the account bucket; that cap is unused.
            Self::OauthStart => Policy { window_secs: 3600, max_ip: 120, max_account: 10 },
            // A success refunds the attempt. The account cap counts failures.
            Self::Passkey => Policy { window_secs: 900, max_ip: 10, max_account: 5 },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectKind {
    Ip,
    Account,
}

impl SubjectKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ip => "ip",
            Self::Account => "account",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    Allowed { count: i32 },
    Limited { count: i32, retry_after_secs: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitErr {
    InvalidSubject,
    Duplicate,
    Internal,
}

impl LimitErr {
    pub const fn message(self) -> &'static str {
        match self {
            Self::InvalidSubject => "invalid subject",
            Self::Duplicate => "duplicate limit (23505)",
            Self::Internal => "internal error",
        }
    }

    /// A 23505 that `ON CONFLICT` did not absorb. It is not a silent success.
    pub fn from_db(err: &sqlx::Error) -> Self {
        let sqlx::Error::Database(db) = err else {
            return Self::Internal;
        };
        if db.code().as_deref() == Some("23505") {
            Self::Duplicate
        } else {
            Self::Internal
        }
    }
}

impl std::fmt::Display for LimitErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, sqlx::FromRow)]
struct UpsertRow {
    count: i32,
    retry_after: i64,
}

/// Spends an attempt. If the bucket is full, the counter does not go up. The row stays committed
/// even if the caller fails afterwards: to give the attempt back, call [`refund`].
pub async fn consume(
    pool: &PgPool,
    scope: Scope,
    kind: SubjectKind,
    subject: &str,
) -> Result<Attempt, LimitErr> {
    let subject = normalize_subject(kind, subject)?;
    let policy = scope.policy();
    let max = policy.max_for(kind);
    let window = policy.window_secs;
    let mut tx = pool.begin().await.map_err(fail)?;
    lock_bucket(&mut tx, scope.as_str(), kind.as_str(), &subject).await?;
    let row = sqlx::query_as::<_, UpsertRow>(UPSERT_SQL)
        .bind(scope.as_str())
        .bind(kind.as_str())
        .bind(&subject)
        .bind(window)
        .bind(max)
        .fetch_one(&mut *tx)
        .await
        .map_err(fail)?;
    let attempt = if row.count < 0 {
        let updated = sqlx::query(
            "UPDATE auth_rate_limits SET count = $4 \
             WHERE scope = $1 AND subject_kind = $2 AND subject = $3 AND count < 0",
        )
        .bind(scope.as_str())
        .bind(kind.as_str())
        .bind(&subject)
        .bind(max)
        .execute(&mut *tx)
        .await
        .map_err(fail)?
        .rows_affected();
        if updated != 1 {
            eprintln!("vitral: auth limit: database error");
            return Err(LimitErr::Internal);
        }
        Attempt::Limited { count: max, retry_after_secs: row.retry_after.max(1) }
    } else {
        Attempt::Allowed { count: row.count }
    };
    tx.commit().await.map_err(fail)?;
    Ok(attempt)
}

/// Refunds a spent attempt if the window is still open. A missing row or an expired
/// window is left alone, so the refund never takes quota from the new window.
pub async fn refund(
    pool: &PgPool,
    scope: Scope,
    kind: SubjectKind,
    subject: &str,
) -> Result<(), LimitErr> {
    let subject = normalize_subject(kind, subject)?;
    let window = scope.policy().window_secs;
    let mut tx = pool.begin().await.map_err(fail)?;
    lock_bucket(&mut tx, scope.as_str(), kind.as_str(), &subject).await?;
    sqlx::query(
        "UPDATE auth_rate_limits \
         SET count = GREATEST(count - 1, 0) \
         WHERE scope = $1 AND subject_kind = $2 AND subject = $3 \
           AND count > 0 \
           AND window_start > now() - make_interval(secs => $4::double precision)",
    )
    .bind(scope.as_str())
    .bind(kind.as_str())
    .bind(&subject)
    .bind(window)
    .execute(&mut *tx)
    .await
    .map_err(fail)?;
    tx.commit().await.map_err(fail)?;
    Ok(())
}

/// Deletes one batch of expired windows (older than the longest window). Uses the
/// `window_start` index.
pub async fn sweep(pool: &PgPool) -> Result<u64, String> {
    let done = sqlx::query(
        "DELETE FROM auth_rate_limits WHERE (scope, subject_kind, subject) IN ( \
            SELECT scope, subject_kind, subject FROM auth_rate_limits \
            WHERE window_start <= now() - make_interval(secs => $1::double precision) \
            LIMIT $2)",
    )
    .bind(LONGEST_WINDOW_SECS)
    .bind(SWEEP_BATCH)
    .execute(pool)
    .await
    .map_err(|_| "database error".to_string())?
    .rows_affected();
    if done > 0 {
        eprintln!("auth rate limit sweep: {done} rows");
    }
    Ok(done)
}

fn fail(err: sqlx::Error) -> LimitErr {
    let mapped = LimitErr::from_db(&err);
    match mapped {
        LimitErr::Duplicate => eprintln!("vitral: auth limit: duplicate limit (23505)"),
        LimitErr::Internal => eprintln!("vitral: auth limit: database error"),
        LimitErr::InvalidSubject => {}
    }
    mapped
}

async fn lock_bucket(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &str,
    kind: &str,
    subject: &str,
) -> Result<(), LimitErr> {
    let material = format!("{scope}\n{kind}\n{subject}");
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(LOCK_CLASS)
        .bind(crate::mutate::tenant_key(&material))
        .execute(&mut **tx)
        .await
        .map_err(fail)?;
    Ok(())
}

fn normalize_subject(kind: SubjectKind, subject: &str) -> Result<String, LimitErr> {
    match kind {
        SubjectKind::Ip => {
            let addr: IpAddr = subject.parse().map_err(|_| LimitErr::InvalidSubject)?;
            Ok(canonical_addr(addr).to_string())
        }
        SubjectKind::Account => {
            if subject.is_empty()
                || subject.len() > 256
                || subject.chars().any(|ch| ch.is_whitespace() || ch.is_control() || ch == '@')
            {
                return Err(LimitErr::InvalidSubject);
            }
            Ok(subject.to_string())
        }
    }
}

pub fn canonical_addr(addr: IpAddr) -> IpAddr {
    match addr {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        other => other,
    }
}

/// Proxies allowed to report the client IP, and the only header read in that case.
/// Without both, the IP is the TCP peer's. An `X-Forwarded-For` from a peer that is not
/// on the list is never used as a key.
#[derive(Debug, Clone)]
pub struct TrustedProxy {
    nets: Vec<ipnet::IpNet>,
    header: Option<String>,
    peer_only_warning: bool,
    /// Why the settings of the environment were rejected (nobody is trusted then).
    rejected: Option<&'static str>,
}

impl TrustedProxy {
    pub fn none() -> Self {
        Self { nets: Vec::new(), header: None, peer_only_warning: false, rejected: None }
    }

    /// Both parts, without logging. A malformed list or header is an error.
    pub fn parse(proxies: &str, header: &str) -> Result<Self, &'static str> {
        let trust = Self::from_settings(Some(proxies), Some(header))?;
        if trust.header.is_none() || trust.nets.is_empty() {
            return Err("the proxy or the header is missing");
        }
        Ok(trust)
    }

    /// `None` or empty counts as absent. Does not log: [`note_closed`](Self::note_closed) does that.
    pub fn from_settings(proxies: Option<&str>, header: Option<&str>) -> Result<Self, &'static str> {
        let proxies = nonempty(proxies);
        let header = nonempty(header);
        match (proxies, header) {
            (None, None) => Ok(Self::none()),
            (None, Some(_)) => Err("a header is set but no proxies are; no header is read"),
            (Some(proxies), None) => Ok(Self {
                nets: parse_nets(proxies)?,
                header: None,
                peer_only_warning: true,
                rejected: None,
            }),
            (Some(proxies), Some(header)) => Ok(Self {
                nets: parse_nets(proxies)?,
                header: Some(parse_header(header)?),
                peer_only_warning: false,
                rejected: None,
            }),
        }
    }

    /// `VITRAL_TRUSTED_PROXIES` and `VITRAL_TRUSTED_PROXY_HEADER`. If either is missing or invalid,
    /// no header is read. A malformed list fails closed (nobody is trusted). Does not log.
    pub fn from_env() -> Self {
        let proxies = std::env::var("VITRAL_TRUSTED_PROXIES").ok();
        let header = std::env::var("VITRAL_TRUSTED_PROXY_HEADER").ok();
        Self::from_settings(proxies.as_deref(), header.as_deref())
            .unwrap_or_else(|reason| Self { rejected: Some(reason), ..Self::none() })
    }

    /// Startup notice when the settings are incomplete or invalid.
    pub fn note_closed(&self) {
        if let Some(reason) = self.rejected {
            eprintln!("vitral: auth proxy: {reason}");
        } else if self.peer_only_warning {
            eprintln!("vitral: auth proxy: trusted proxies are set but no header is; using the peer IP");
        }
    }

    pub fn reads_forwarded_header(&self) -> bool {
        self.header.is_some() && !self.nets.is_empty()
    }

    pub fn peer_only_warning(&self) -> bool {
        self.peer_only_warning
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn parse_nets(list: &str) -> Result<Vec<ipnet::IpNet>, &'static str> {
    let mut nets = Vec::new();
    for raw in list.split(',') {
        let net = parse_one(raw).map_err(|_| "VITRAL_TRUSTED_PROXIES is invalid; no header is read")?;
        if !nets.contains(&net) {
            nets.push(net);
        }
    }
    if nets.is_empty() {
        return Err("VITRAL_TRUSTED_PROXIES is invalid; no header is read");
    }
    Ok(nets)
}

fn parse_one(raw: &str) -> Result<ipnet::IpNet, ()> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(());
    }
    let net = if let Ok(net) = text.parse::<ipnet::IpNet>() {
        net.trunc()
    } else if let Ok(addr) = text.parse::<IpAddr>() {
        ipnet::IpNet::from(canonical_addr(addr))
    } else {
        return Err(());
    };
    Ok(canonicalize_net(net))
}

fn canonicalize_net(net: ipnet::IpNet) -> ipnet::IpNet {
    if let ipnet::IpNet::V6(v6) = net
        && v6.prefix_len() == 128
        && let Some(v4) = v6.addr().to_ipv4_mapped()
    {
        return ipnet::IpNet::from(IpAddr::V4(v4));
    }
    net
}

fn parse_header(header: &str) -> Result<String, &'static str> {
    let header = header.trim();
    let ok = !header.is_empty()
        && header.len() <= 64
        && header.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if !ok {
        return Err("VITRAL_TRUSTED_PROXY_HEADER is invalid; no header is read");
    }
    Ok(header.to_ascii_lowercase())
}

/// IP used as the subject. The header only counts if the peer is on the list and the
/// name matches the configured one. It takes the rightmost address across all lines of
/// that header (the hop added by the immediate proxy, even if it is on a separate line).
/// If that hop is not an IP, the peer is kept: it never walks left, since that part is
/// what the client can forge.
/// Same as [`client_ip`], but reads `HeaderMap::iter` so repeated lines are not merged
/// into the first one. `HeaderMap::get` only returns that first line.
pub fn client_ip_from_headers(
    peer: IpAddr,
    trust: &TrustedProxy,
    headers: &axum::http::HeaderMap,
) -> IpAddr {
    let pairs: Vec<(&str, &str)> = headers
        .iter()
        .filter_map(|(name, value)| {
            let text = value.to_str().ok()?;
            Some((name.as_str(), text))
        })
        .collect();
    client_ip(peer, trust, &pairs)
}

/// The client's address only when a trusted proxy named it. `None` when the key is the TCP peer,
/// which may be an app server and says nothing about the client.
pub fn forwarded_ip_from_headers(
    peer: IpAddr,
    trust: &TrustedProxy,
    headers: &axum::http::HeaderMap,
) -> Option<IpAddr> {
    let ip = client_ip_from_headers(peer, trust, headers);
    (ip != canonical_addr(peer)).then_some(ip)
}

pub fn client_ip(peer: IpAddr, trust: &TrustedProxy, headers: &[(&str, &str)]) -> IpAddr {
    let peer = canonical_addr(peer);
    let Some(name) = trust.header.as_deref() else {
        return peer;
    };
    if trust.nets.is_empty() || !trust.nets.iter().any(|net| net.contains(&peer)) {
        return peer;
    }
    // The last line: HAProxy `option forwardfor` appends its own after the client's.
    // RFC 9110 joins repeated lines in order, so the rightmost hop is on that line.
    let Some(value) = headers
        .iter()
        .rev()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| *value)
    else {
        return peer;
    };
    let Some(token) = value.split(',').next_back() else {
        return peer;
    };
    let token = token.trim();
    let token = token.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')).unwrap_or(token);
    token.parse::<IpAddr>().map(canonical_addr).unwrap_or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_fit_in_longest_window() {
        assert_eq!(Scope::SignIn.policy(), Policy { window_secs: 3600, max_ip: 30, max_account: 10 });
        assert_eq!(Scope::SignUp.policy(), Policy { window_secs: 3600, max_ip: 10, max_account: 5 });
        assert_eq!(Scope::Recovery.policy(), Policy { window_secs: 3600, max_ip: 10, max_account: 5 });
        assert_eq!(Scope::Verification.policy(), Policy { window_secs: 3600, max_ip: 20, max_account: 10 });
        assert_eq!(Scope::Otp.policy(), Policy { window_secs: 900, max_ip: 10, max_account: 5 });
        assert_eq!(Scope::Totp.policy(), Policy { window_secs: 900, max_ip: 10, max_account: 5 });
        assert_eq!(Scope::Oauth.policy(), Policy { window_secs: 3600, max_ip: 30, max_account: 10 });
        assert_eq!(Scope::OauthStart.policy(), Policy { window_secs: 3600, max_ip: 120, max_account: 10 });
        assert_eq!(Scope::Passkey.policy(), Policy { window_secs: 900, max_ip: 10, max_account: 5 });
        assert!(Scope::OauthStart.policy().max_ip > Scope::Oauth.policy().max_ip);
        for scope in Scope::ALL {
            let policy = scope.policy();
            assert!(policy.window_secs > 0 && policy.window_secs <= LONGEST_WINDOW_SECS);
            assert!(policy.max_ip >= 1 && policy.max_account >= 1);
            assert!(!scope.as_str().is_empty());
        }
    }

    #[test]
    fn increment_does_not_drop_row() {
        assert!(UPSERT_SQL.contains("ON CONFLICT"));
        assert!(UPSERT_SQL.contains("count + 1"));
        assert!(!UPSERT_SQL.to_ascii_uppercase().contains("DO NOTHING"));
        assert!(UPSERT_SQL.contains("count >= $5 THEN -1"));
    }

    #[test]
    fn subject_is_not_a_secret() {
        assert!(normalize_subject(SubjectKind::Account, "user@example.com").is_err());
        assert!(normalize_subject(SubjectKind::Account, "a secret phrase").is_err());
        assert!(normalize_subject(SubjectKind::Account, "").is_err());
        assert!(normalize_subject(SubjectKind::Account, &"a".repeat(257)).is_err());
        assert_eq!(normalize_subject(SubjectKind::Account, "user_1").unwrap(), "user_1");
        assert!(normalize_subject(SubjectKind::Ip, "not-an-ip").is_err());
        assert_eq!(
            normalize_subject(SubjectKind::Ip, "::ffff:203.0.113.5").unwrap(),
            "203.0.113.5"
        );
        assert_eq!(
            normalize_subject(SubjectKind::Ip, "2001:0db8:0000:0000:0000:0000:0000:0001").unwrap(),
            "2001:db8::1"
        );
    }

    #[test]
    fn untrusted_header_is_not_a_key() {
        let peer: IpAddr = "203.0.113.10".parse().unwrap();
        let headers = [("X-Forwarded-For", "198.51.100.20"), ("x-real-ip", "198.51.100.21")];
        assert_eq!(client_ip(peer, &TrustedProxy::none(), &headers), peer);

        let listed = TrustedProxy::parse("10.0.0.0/8", "x-forwarded-for").unwrap();
        assert!(listed.reads_forwarded_header());
        assert_eq!(client_ip(peer, &listed, &headers), peer);

        let proxy: IpAddr = "10.1.2.3".parse().unwrap();
        let client = client_ip(proxy, &listed, &[("x-forwarded-for", "1.2.3.4, 198.51.100.9")]);
        assert_eq!(client, "198.51.100.9".parse::<IpAddr>().unwrap());

        let garbage = client_ip(proxy, &listed, &[("x-forwarded-for", "198.51.100.9, nope")]);
        assert_eq!(garbage, proxy);

        let other = client_ip(proxy, &listed, &[("x-real-ip", "198.51.100.9")]);
        assert_eq!(other, proxy);

        let mapped_peer: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        let mapped = TrustedProxy::parse("::ffff:10.0.0.1", "X-Forwarded-For").unwrap();
        let got = client_ip(mapped_peer, &mapped, &[("X-Forwarded-For", "203.0.113.9")]);
        assert_eq!(got, "203.0.113.9".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn last_forwarded_line_belongs_to_proxy() {
        let proxy: IpAddr = "10.1.2.3".parse().unwrap();
        let listed = TrustedProxy::parse("10.0.0.0/8", "x-forwarded-for").unwrap();
        // The client sends the first line. The trusted proxy appends its own after it.
        let lines = [("x-forwarded-for", "6.6.6.6"), ("x-forwarded-for", "198.51.100.9")];
        assert_eq!(client_ip(proxy, &listed, &lines), "198.51.100.9".parse::<IpAddr>().unwrap());

        let rightmost_of_last = [
            ("x-forwarded-for", "6.6.6.6, 1.1.1.1"),
            ("X-Forwarded-For", "1.2.3.4, 198.51.100.44"),
        ];
        assert_eq!(
            client_ip(proxy, &listed, &rightmost_of_last),
            "198.51.100.44".parse::<IpAddr>().unwrap()
        );

        let outsider: IpAddr = "203.0.113.10".parse().unwrap();
        assert_eq!(client_ip(outsider, &listed, &lines), outsider);
        assert_eq!(client_ip(proxy, &TrustedProxy::none(), &lines), proxy);
    }

    #[test]
    fn header_map_does_not_merge_lines() {
        let proxy: IpAddr = "10.1.2.3".parse().unwrap();
        let listed = TrustedProxy::parse("10.0.0.0/8", "x-forwarded-for").unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.append(
            "x-forwarded-for",
            axum::http::HeaderValue::from_static("6.6.6.6, 1.1.1.1"),
        );
        headers.append(
            "x-forwarded-for",
            axum::http::HeaderValue::from_static("198.51.100.9"),
        );
        headers.append("x-real-ip", axum::http::HeaderValue::from_static("203.0.113.8"));
        assert_eq!(
            client_ip_from_headers(proxy, &listed, &headers),
            "198.51.100.9".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn malformed_config_does_not_open_header() {
        assert!(TrustedProxy::parse("not-a-network", "x-forwarded-for").is_err());
        assert!(TrustedProxy::parse("10.0.0.1", "x-forwarded-for, x-real-ip").is_err());
        assert!(TrustedProxy::parse("10.0.0.1", "").is_err());
        let only_proxies = TrustedProxy::from_settings(Some("10.0.0.1"), None).unwrap();
        assert!(only_proxies.peer_only_warning());
        assert!(!only_proxies.reads_forwarded_header());
        let peer: IpAddr = "10.0.0.1".parse().unwrap();
        let ip = client_ip(peer, &only_proxies, &[("x-forwarded-for", "198.51.100.8")]);
        assert_eq!(ip, peer);
        assert!(TrustedProxy::from_settings(None, Some("x-forwarded-for")).is_err());
        let closed = TrustedProxy::from_settings(None, None).unwrap();
        assert!(!closed.reads_forwarded_header());
        assert!(!closed.peer_only_warning());
    }
}
