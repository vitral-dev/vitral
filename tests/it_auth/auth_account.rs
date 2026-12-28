//! `GET /auth/account`: the signed-in user's own summary. Same bearer and origin rules as
//! `GET /auth/sessions`, and nothing secret in the answer.
#![allow(clippy::await_holding_lock)]

use serde_json::{Value, json};
use vitral::envvars;
use vitral::harness::TestServer;

use crate::support::{
    EnvGuard, GithubMock, PASSWORD, Reply, env_lock, get, github_sign_in, http_base, post,
    seed_password_user, seed_session, send, start_native,
};

const EMAIL: &str = "ana@x.test";
const TOTP_SECRET: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";

async fn account(base: &str, access: &str) -> Reply {
    get(&format!("{base}/auth/account"), access).await
}

async fn summary(base: &str, access: &str) -> Value {
    let reply = account(base, access).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    reply.body
}

async fn insert_totp(server: &TestServer, user: &str, status: &str) {
    let key = envvars::master_key().unwrap().unwrap();
    let (nonce, ciphertext) = envvars::encrypt(&key, &format!("totp:{user}"), TOTP_SECRET).unwrap();
    sqlx::query(
        "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce) VALUES ($1, $2, $3, $4) \
         ON CONFLICT (user_id) DO UPDATE SET status = excluded.status",
    )
    .bind(user)
    .bind(status)
    .bind(ciphertext)
    .bind(nonce)
    .execute(server.pool())
    .await
    .unwrap();
}

async fn insert_passkey(server: &TestServer, user: &str, id: &str) {
    sqlx::query(
        "INSERT INTO auth_passkeys (id, user_id, credential_id, public_key, counter, transports, name, rp_id) \
         VALUES ($1, $2, $3, '{\"cred\":\"sentinel-public-key\"}'::jsonb, 0, '{}', 'sentinel-passkey-name', 'app.test')",
    )
    .bind(id)
    .bind(user)
    .bind(id.as_bytes().to_vec())
    .execute(server.pool())
    .await
    .unwrap();
}

async fn insert_email(server: &TestServer, user: &str, email: &str, verified_at: &str) {
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id, verified_at) VALUES ($1, $2, $3::timestamptz)")
        .bind(email)
        .bind(user)
        .bind(verified_at)
        .execute(server.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn requires_a_live_native_session_and_an_allowed_origin() {
    let _lock = env_lock().lock().await;
    let _env = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let url = format!("{base}/auth/account");
    seed_password_user(&server, "ana", EMAIL).await;
    let (_, access) = seed_session(&server, "ana", "refresh-ana").await;

    let anonymous = send("GET", &url, None, None, &[]).await;
    assert_eq!(
        (anonymous.status, anonymous.body["error"].as_str()),
        (401, Some("token is required"))
    );
    let garbage = account(&base, "not-a-token").await;
    assert_eq!(garbage.status, 401, "{}", garbage.text);

    let evil = send(
        "GET",
        &url,
        Some(&access),
        None,
        &[("origin", "https://evil.test")],
    )
    .await;
    assert_eq!(
        (evil.status, evil.body["error"].as_str()),
        (403, Some("origin not allowed"))
    );
    let app = send(
        "GET",
        &url,
        Some(&access),
        None,
        &[("origin", "https://app.test")],
    )
    .await;
    assert_eq!(app.status, 200, "{}", app.text);
    assert_eq!(
        app.header("access-control-allow-origin").as_deref(),
        Some("https://app.test")
    );
    let preflight = send(
        "OPTIONS",
        &url,
        None,
        None,
        &[("origin", "https://app.test")],
    )
    .await;
    assert_eq!(preflight.status, 204);

    let out = post(&format!("{base}/auth/sign-out"), &access, "{}").await;
    assert_eq!(out.status, 200, "{}", out.text);
    let revoked = account(&base, &access).await;
    assert_eq!(
        (revoked.status, revoked.body["error"].as_str()),
        (401, Some("NOT_LOGGED_IN"))
    );

    let (_, access) = seed_session(&server, "ana", "refresh-ana-2").await;
    assert_eq!(account(&base, &access).await.status, 200);
    sqlx::query(
        "INSERT INTO auth_users (user_id, disabled_at) VALUES ('ana', now()) \
         ON CONFLICT (user_id) DO UPDATE SET disabled_at = now()",
    )
    .execute(server.pool())
    .await
    .unwrap();
    let disabled = account(&base, &access).await;
    assert_eq!(
        (disabled.status, disabled.body["error"].as_str()),
        (401, Some("NOT_LOGGED_IN"))
    );
    server.shutdown().await;
}

#[tokio::test]
async fn summarizes_the_password_the_factors_and_the_addresses_of_the_caller_only() {
    let _lock = env_lock().lock().await;
    let _env = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    seed_password_user(&server, "ana", EMAIL).await;
    let (_, access) = seed_session(&server, "ana", "refresh-ana").await;
    let expected = json!({
        "userId": "ana",
        "email": EMAIL,
        "emailVerified": true,
        "hasPassword": true,
        "totpEnabled": false,
        "passkeyCount": 0,
        "providers": [],
    });
    assert_eq!(summary(&base, &access).await, expected);

    // A pending enrollment is not a factor yet.
    insert_totp(&server, "ana", "pending").await;
    assert_eq!(summary(&base, &access).await["totpEnabled"], false);
    insert_totp(&server, "ana", "active").await;
    assert_eq!(summary(&base, &access).await["totpEnabled"], true);

    insert_passkey(&server, "ana", "pk-1").await;
    insert_passkey(&server, "ana", "pk-2").await;
    assert_eq!(summary(&base, &access).await["passkeyCount"], 2);

    // The last address verified wins; a tie goes to the first by name.
    insert_email(&server, "ana", "old@x.test", "2001-01-01T00:00:00Z").await;
    assert_eq!(summary(&base, &access).await["email"], EMAIL);
    insert_email(&server, "ana", "b@x.test", "2101-01-01T00:00:00Z").await;
    insert_email(&server, "ana", "a@x.test", "2101-01-01T00:00:00Z").await;
    assert_eq!(summary(&base, &access).await["email"], "a@x.test");

    // Another user sees none of it, and a user without a verified address gets null.
    let (_, other) = seed_session(&server, "bea", "refresh-bea").await;
    assert_eq!(
        summary(&base, &other).await,
        json!({
            "userId": "bea",
            "email": null,
            "emailVerified": false,
            "hasPassword": false,
            "totpEnabled": false,
            "passkeyCount": 0,
            "providers": [],
        })
    );

    let phc: String = sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = 'ana'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let dump = account(&base, &access).await.dump();
    for secret in [
        phc.as_str(),
        "$argon2",
        PASSWORD,
        TOTP_SECRET,
        "refresh-ana",
        "sentinel",
        access.as_str(),
    ] {
        assert!(!dump.contains(secret), "the summary carries a secret");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn lists_linked_providers_once_and_sorted() {
    let _lock = env_lock().lock().await;
    let _env = EnvGuard::take();
    let _github = GithubMock::start(4242, "octo@x.test").await;
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let signed = github_sign_in(&base).await;
    assert_eq!(signed.status, 200, "{}", signed.text);
    let access = signed.body["accessToken"].as_str().unwrap().to_string();

    let first = summary(&base, &access).await;
    assert_eq!(first["providers"], json!(["github"]));
    assert_eq!(first["email"], "octo@x.test");
    assert_eq!(first["hasPassword"], false);

    let user = first["userId"].as_str().unwrap();
    for (provider, account) in [
        ("google", "sentinel-1"),
        ("google", "sentinel-2"),
        ("github", "sentinel-3"),
    ] {
        sqlx::query("INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ($1, $2, $3)")
            .bind(provider)
            .bind(account)
            .bind(user)
            .execute(server.pool())
            .await
            .unwrap();
    }
    let reply = account(&base, &access).await;
    assert_eq!(reply.body["providers"], json!(["github", "google"]));
    assert!(!reply.text.contains("sentinel") && !reply.text.contains("4242"));
    server.shutdown().await;
}
