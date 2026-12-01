//! Persisted limits, audit, and the argon2 cap. There is no public sign-in.
//! Each test opens its schema on its own runtime and closes it when done. A static pool
//! does not work: the runtime of the first `#[tokio::test]` dies and the pool is left hanging.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use vitral::auth_audit::{self, AuditErr, Event};
use vitral::auth_limits::{self, Attempt, LimitErr, Scope, SubjectKind, TrustedProxy};
use vitral::auth_password::{self, PasswordErr};

struct Db {
    /// `None` after [`Db::close`]: `Drop` no longer has to drop the schema.
    admin: Option<sqlx::PgPool>,
    pool: sqlx::PgPool,
    name: String,
    url: String,
}

impl Db {
    async fn close(mut self) {
        self.pool.close().await;
        if let Some(admin) = self.admin.take() {
            let _ = vitral::db::drop_schema(&admin, &self.name).await;
        }
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if self.admin.is_none() {
            return;
        }
        let url = self.url.clone();
        let name = self.name.clone();
        // No join: this runs during an unwind, and waiting here would wedge the test's runtime.
        let _ = std::thread::Builder::new().name("drop-schema".into()).spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            rt.block_on(async move {
                let Ok(admin) = vitral::db::admin_pool(&url).await else {
                    return;
                };
                let _ = vitral::db::drop_schema(&admin, &name).await;
            });
        });
    }
}

async fn db() -> Db {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let admin = vitral::db::admin_pool(&url).await.expect("DATABASE_URL");
    let name = vitral::db::schema_name();
    vitral::db::create_schema(&admin, &name).await.unwrap();
    let opts = vitral::db::options_for(&url, &name).unwrap();
    // 8 simultaneous consumes in the concurrent test, plus some headroom.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(12)
        .acquire_timeout(vitral::limits::acquire_timeout())
        .connect_with(opts)
        .await
        .unwrap();
    vitral::db::apply_schema(&pool).await.unwrap();
    Db { admin: Some(admin), pool, name, url }
}

fn account() -> String {
    format!("m4{}", ulid::Ulid::new().to_string().to_ascii_lowercase())
}

fn doc_ip() -> String {
    let bytes = ulid::Ulid::new().to_bytes();
    // Eight groups: 2001:db8 plus six from the low 12 bytes. The stored form is the canonical one
    // (`::` if a group ends up zero), which is the bucket key.
    let raw = format!(
        "2001:db8:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}",
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12],
        bytes[13], bytes[14], bytes[15]
    );
    auth_limits::canonical_addr(raw.parse().unwrap()).to_string()
}

async fn stored(pool: &sqlx::PgPool, scope: Scope, kind: SubjectKind, subject: &str) -> Option<i32> {
    sqlx::query_scalar(
        "SELECT count FROM auth_rate_limits \
         WHERE scope = $1 AND subject_kind = $2 AND subject = $3",
    )
    .bind(scope.as_str())
    .bind(kind.as_str())
    .bind(subject)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn age(pool: &sqlx::PgPool, scope: Scope, kind: SubjectKind, subject: &str, secs: i64) {
    sqlx::query(
        "UPDATE auth_rate_limits \
         SET window_start = now() - make_interval(secs => $4::double precision) \
         WHERE scope = $1 AND subject_kind = $2 AND subject = $3",
    )
    .bind(scope.as_str())
    .bind(kind.as_str())
    .bind(subject)
    .bind(secs)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn ip_and_account_have_separate_caps() {
    let db = db().await;
    let pool = &db.pool;
    let policy = Scope::SignUp.policy();
    let account_id = account();
    let other_account = account();
    let ip = doc_ip();
    let other_ip = doc_ip();

    for i in 1..=policy.max_account {
        match auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &account_id).await.unwrap() {
            Attempt::Allowed { count } => assert_eq!(count, i),
            Attempt::Limited { .. } => panic!("the account filled up before the cap"),
        }
    }
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &account_id).await.unwrap(),
        Attempt::Limited { count, .. } if count == policy.max_account
    ));
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &other_account).await.unwrap(),
        Attempt::Allowed { count: 1 }
    ));

    for i in 1..=policy.max_ip {
        match auth_limits::consume(pool, Scope::SignUp, SubjectKind::Ip, &ip).await.unwrap() {
            Attempt::Allowed { count } => assert_eq!(count, i),
            Attempt::Limited { .. } => panic!("the ip filled up before the cap"),
        }
    }
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Ip, &ip).await.unwrap(),
        Attempt::Limited { count, .. } if count == policy.max_ip
    ));
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Ip, &other_ip).await.unwrap(),
        Attempt::Allowed { count: 1 }
    ));
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Account, &account_id).await, Some(policy.max_account));
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Ip, &ip).await, Some(policy.max_ip));
    db.close().await;
}

#[tokio::test]
async fn refund_reopens_attempt_and_failure_keeps_it() {
    let db = db().await;
    let pool = &db.pool;
    let max = Scope::SignUp.policy().max_account;
    let subject = account();
    auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &subject).await.unwrap();
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Account, &subject).await, Some(1));
    auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &subject).await.unwrap();
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Account, &subject).await, Some(2));

    let fresh = account();
    for _ in 0..max {
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &fresh).await.unwrap();
    }
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &fresh).await.unwrap(),
        Attempt::Limited { .. }
    ));
    auth_limits::refund(pool, Scope::SignUp, SubjectKind::Account, &fresh).await.unwrap();
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Account, &fresh).await, Some(max - 1));
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &fresh).await.unwrap(),
        Attempt::Allowed { count } if count == max
    ));
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &fresh).await.unwrap(),
        Attempt::Limited { count, .. } if count == max
    ));
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Account, &fresh).await, Some(max));
    db.close().await;
}

#[tokio::test]
async fn expired_window_starts_over() {
    let db = db().await;
    let pool = &db.pool;
    let window = Scope::SignUp.policy().window_secs;
    let max = Scope::SignUp.policy().max_account;
    let subject = account();
    for _ in 0..max {
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &subject).await.unwrap();
    }
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &subject).await.unwrap(),
        Attempt::Limited { .. }
    ));

    // A few seconds before the edge: still inside even if the process lags a little.
    age(pool, Scope::SignUp, SubjectKind::Account, &subject, window - 5).await;
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &subject).await.unwrap(),
        Attempt::Limited { count, .. } if count == max
    ));
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Account, &subject).await, Some(max));

    age(pool, Scope::SignUp, SubjectKind::Account, &subject, window).await;
    assert!(matches!(
        auth_limits::consume(pool, Scope::SignUp, SubjectKind::Account, &subject).await.unwrap(),
        Attempt::Allowed { count: 1 }
    ));
    db.close().await;
}

#[tokio::test]
async fn refund_does_not_touch_expired_window() {
    let db = db().await;
    let pool = &db.pool;
    let window = Scope::Otp.policy().window_secs;
    let subject = account();
    for _ in 0..3 {
        auth_limits::consume(pool, Scope::Otp, SubjectKind::Account, &subject).await.unwrap();
    }
    age(pool, Scope::Otp, SubjectKind::Account, &subject, window + 1).await;
    auth_limits::refund(pool, Scope::Otp, SubjectKind::Account, &subject).await.unwrap();
    assert_eq!(stored(pool, Scope::Otp, SubjectKind::Account, &subject).await, Some(3));
    assert!(matches!(
        auth_limits::consume(pool, Scope::Otp, SubjectKind::Account, &subject).await.unwrap(),
        Attempt::Allowed { count: 1 }
    ));
    db.close().await;
}

#[tokio::test]
async fn untrusted_header_is_not_stored() {
    let db = db().await;
    let pool = &db.pool;
    let peer: std::net::IpAddr = doc_ip().parse().unwrap();
    let forwarded = "198.51.100.77";
    let headers = [("x-forwarded-for", forwarded), ("x-real-ip", "198.51.100.78")];
    let ip = auth_limits::client_ip(peer, &TrustedProxy::none(), &headers);
    assert_eq!(ip, peer);
    auth_limits::consume(pool, Scope::SignIn, SubjectKind::Ip, &ip.to_string()).await.unwrap();
    assert_eq!(stored(pool, Scope::SignIn, SubjectKind::Ip, &peer.to_string()).await, Some(1));
    assert_eq!(stored(pool, Scope::SignIn, SubjectKind::Ip, forwarded).await, None);

    let trust = TrustedProxy::parse("10.0.0.1", "x-forwarded-for").unwrap();
    let outsider: std::net::IpAddr = doc_ip().parse().unwrap();
    let kept = auth_limits::client_ip(outsider, &trust, &[("x-forwarded-for", forwarded)]);
    assert_eq!(kept, outsider);
    db.close().await;
}

#[tokio::test]
async fn mapped_ip_is_stored_as_v4() {
    let db = db().await;
    let pool = &db.pool;
    let byte = ulid::Ulid::new().to_bytes()[15];
    let raw = format!("::ffff:203.0.113.{byte}");
    let canonical = format!("203.0.113.{byte}");
    auth_limits::consume(pool, Scope::Verification, SubjectKind::Ip, &raw).await.unwrap();
    assert_eq!(stored(pool, Scope::Verification, SubjectKind::Ip, &canonical).await, Some(1));
    assert_eq!(stored(pool, Scope::Verification, SubjectKind::Ip, &raw).await, None);
    db.close().await;
}

#[tokio::test]
async fn concurrent_consumes_do_not_exceed_cap() {
    let db = db().await;
    let pool = &db.pool;
    let max = Scope::SignUp.policy().max_account;
    let subject = account();
    let mut tasks = Vec::new();
    for _ in 0..(max + 3) {
        let pool = pool.clone();
        let subject = subject.clone();
        tasks.push(tokio::spawn(async move {
            auth_limits::consume(&pool, Scope::SignUp, SubjectKind::Account, &subject).await.unwrap()
        }));
    }
    let mut allowed = 0i32;
    let mut limited = 0i32;
    for task in tasks {
        match task.await.unwrap() {
            Attempt::Allowed { .. } => allowed += 1,
            Attempt::Limited { count, retry_after_secs } => {
                assert_eq!(count, max);
                assert!(retry_after_secs >= 1);
                limited += 1;
            }
        }
    }
    assert_eq!(allowed, max);
    assert_eq!(limited, 3);
    assert_eq!(stored(pool, Scope::SignUp, SubjectKind::Account, &subject).await, Some(max));
    db.close().await;
}

#[tokio::test]
async fn sweep_deletes_old_rows_and_audit_does_not_store_secrets() {
    let db = db().await;
    let pool = &db.pool;
    let old_subject = account();
    sqlx::query(
        "INSERT INTO auth_rate_limits (scope, subject_kind, subject, count, window_start) \
         VALUES ('sign_in', 'account', $1, 2, now() - interval '2 hours')",
    )
    .bind(&old_subject)
    .execute(pool)
    .await
    .unwrap();
    let fresh = account();
    auth_limits::consume(pool, Scope::SignIn, SubjectKind::Account, &fresh).await.unwrap();
    let removed = auth_limits::sweep(pool).await.unwrap();
    assert!(removed >= 1);
    assert_eq!(stored(pool, Scope::SignIn, SubjectKind::Account, &old_subject).await, None);
    assert_eq!(stored(pool, Scope::SignIn, SubjectKind::Account, &fresh).await, Some(1));

    let user = account();
    for event in Event::ALL {
        auth_audit::append(pool, event, Some(&user), None, &json!({})).await.unwrap();
    }
    auth_audit::append(
        pool,
        Event::KeyRotation,
        None,
        None,
        &json!({
            "kid": "AbCdEf0123456789_-abcd",
            "previous_kid": "ZzYyXx0123456789_-wxyz"
        }),
    )
    .await
    .unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_audit WHERE user_id = $1")
        .bind(&user)
        .fetch_one(pool)
        .await
        .unwrap();
    let rejected = auth_audit::append(pool, Event::SignInFailure, Some(&user), None, &json!({"password": "no"}))
        .await
        .unwrap_err();
    assert_eq!(rejected, AuditErr::InvalidMeta);
    let after: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_audit WHERE user_id = $1")
        .bind(&user)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(before, after);

    let stale = account();
    auth_audit::append(pool, Event::Import, Some(&stale), None, &json!({})).await.unwrap();
    sqlx::query("UPDATE auth_audit SET at = now() - interval '91 days' WHERE user_id = $1")
        .bind(&stale)
        .execute(pool)
        .await
        .unwrap();
    let kept = account();
    auth_audit::append(pool, Event::AdminAction, Some(&kept), Some("sid_1"), &json!({})).await.unwrap();
    let audited = auth_audit::sweep(pool).await.unwrap();
    assert!(audited >= 1);
    let stale_left: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_audit WHERE user_id = $1")
        .bind(&stale)
        .fetch_one(pool)
        .await
        .unwrap();
    let kept_left: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_audit WHERE user_id = $1")
        .bind(&kept)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(stale_left, 0);
    assert_eq!(kept_left, 1);
    db.close().await;
}

#[tokio::test]
async fn unique_violation_that_is_not_an_increment_is_an_error() {
    let db = db().await;
    let pool = &db.pool;
    let subject = account();
    let insert = "INSERT INTO auth_rate_limits (scope, subject_kind, subject, count, window_start) \
                  VALUES ('sign_in', 'account', $1, 1, now())";
    sqlx::query(insert).bind(&subject).execute(pool).await.unwrap();
    let err = sqlx::query(insert).bind(&subject).execute(pool).await.unwrap_err();
    assert_eq!(LimitErr::from_db(&err), LimitErr::Duplicate);
    assert_eq!(LimitErr::from_db(&err).message(), "duplicate limit (23505)");
    db.close().await;
}

#[tokio::test]
async fn argon2_cap_bounds_hashing() {
    let _guard = password_lock().lock().await;
    auth_password::reset_in_flight_peak();
    assert_eq!(auth_password::hashes_in_flight(), 0);
    let n = auth_password::MAX_CONCURRENT;
    assert_eq!(
        auth_password::MEMORY_CAP_KIB,
        auth_password::ARGON2_MEMORY_KIB * n as u32
    );
    let entered = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicBool::new(false));
    let mut tasks = Vec::new();
    for _ in 0..n + 1 {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        tasks.push(tokio::spawn(async move {
            auth_password::run_in_hash_pool(move || {
                entered.fetch_add(1, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok::<(), vitral::auth_password::PasswordErr>(())
            })
            .await
            .unwrap();
        }));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while entered.load(Ordering::SeqCst) < n {
        assert!(std::time::Instant::now() < deadline, "the slots never filled");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(entered.load(Ordering::SeqCst), n);
    assert_eq!(auth_password::in_flight_peak(), n);
    assert_eq!(auth_password::hashes_in_flight(), n);
    release.store(true, Ordering::SeqCst);
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(auth_password::hashes_in_flight(), 0);

    auth_password::reset_in_flight_peak();
    let password = "test-password-1";
    let mut hashes = Vec::new();
    for _ in 0..n + 1 {
        hashes.push(tokio::spawn(async move {
            let phc = auth_password::hash_password(password).await.unwrap();
            auth_password::verify_password(password, &phc).await.unwrap();
            phc
        }));
    }
    for task in hashes {
        let phc = task.await.unwrap();
        assert!(phc.starts_with("$argon2id$v=19$"), "unexpected phc");
        assert!(phc.contains("m=19456,t=2,p=1"), "unexpected phc");
        assert!(!auth_password::needs_rehash(&phc));
    }
    assert!(auth_password::in_flight_peak() <= n);
    assert!(auth_password::in_flight_peak() >= 1);
    assert_eq!(auth_password::hashes_in_flight(), 0);
    assert_eq!(
        auth_password::hash_password("short").await.unwrap_err(),
        PasswordErr::TooShort
    );
}

fn password_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}
