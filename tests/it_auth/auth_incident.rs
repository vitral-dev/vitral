//! Emergency key rotation: the old keys are gone at once, every session is revoked and the live
//! subscriptions are cut. Never prints tokens, passwords or key material.
#![allow(clippy::await_holding_lock)]

use std::collections::BTreeSet;
use std::time::Duration;

use crate::support;

use serde_json::{Value, json};
use support::*;
use vitral::access::Mode;
use vitral::auth::AuthFail;
use vitral::deploy::ScenesSource;
use vitral::envvars;
use vitral::harness::{self, TestServer, WsClient};
use vitral::subscribe::Engine;

const WRONG_MASTER_KEY: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

const NOTES: &str = r#"
query("notes:list", {
  access: { public: "documents for the incident test" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => await ctx.db.query("notes").where({ tenantId: args.tenantId }).collect(),
});
"#;

fn native_config() -> String {
    config(Some(&["password"]))
}

fn scene() -> Scene {
    Scene::write_source(&native_config(), &format!("{SCENE}\n{NOTES}"))
}

fn rotate_url(base: &str) -> String {
    format!("{base}/admin/auth/keys/emergency-rotate")
}

fn kid_of(token: &str) -> String {
    jsonwebtoken::decode_header(token).unwrap().kid.unwrap()
}

async fn whoami(base: &str, access: &str) -> Reply {
    post(&format!("{base}/api/query"), access, r#"{"path":"whoami"}"#).await
}

async fn jwks_kids(base: &str) -> Vec<String> {
    let reply = send("GET", &format!("{base}/auth/.well-known/jwks.json"), None, None, &[]).await;
    assert_eq!(reply.status, 200);
    reply.body["keys"].as_array().unwrap().iter().map(|key| key["kid"].as_str().unwrap().to_string()).collect()
}

async fn stored_kids(pool: &sqlx::PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT kid FROM auth_signing_keys ORDER BY created_at").fetch_all(pool).await.unwrap()
}

/// `kid`, nonce and ciphertext of the current signing key.
type StoredSecret = (String, Vec<u8>, Vec<u8>);

async fn stored_secret(pool: &sqlx::PgPool) -> StoredSecret {
    sqlx::query_as(
        "SELECT kid, private_key_nonce, private_key_ciphertext FROM auth_signing_keys WHERE retired_at IS NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn store_secret(pool: &sqlx::PgPool, (kid, nonce, ciphertext): &StoredSecret) {
    let done = sqlx::query(
        "UPDATE auth_signing_keys SET private_key_nonce = $2, private_key_ciphertext = $3 WHERE kid = $1",
    )
    .bind(kid)
    .bind(nonce)
    .bind(ciphertext)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(done.rows_affected(), 1);
}

/// The same signing key, encrypted with another master key.
fn reencrypted((kid, nonce, ciphertext): &StoredSecret, from: &str, to: &str) -> StoredSecret {
    let key = |raw: &str| envvars::parse_key(raw).unwrap();
    let pem = envvars::decrypt(&key(from), kid, nonce, ciphertext).unwrap();
    let (nonce, ciphertext) = envvars::encrypt(&key(to), kid, &pem).unwrap();
    (kid.clone(), nonce, ciphertext)
}

async fn open_sessions(pool: &sqlx::PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM auth_sessions WHERE revoked_at IS NULL").await
}

async fn metas(pool: &sqlx::PgPool, event: &str) -> Vec<Value> {
    sqlx::query_scalar::<_, sqlx::types::Json<Value>>("SELECT meta FROM auth_audit WHERE event = $1 ORDER BY id")
        .bind(event)
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|meta| meta.0)
        .collect()
}

/// A tab signed in with `access`, subscribed to the notes of tenant `t`.
async fn subscribed(url: &str, access: &str, id: &str) -> WsClient {
    let client = WsClient::connect_anonymous(url).await.unwrap();
    client.authenticate(Some(access)).await.unwrap();
    let first = client.subscribe(id, "notes:list", json!({"tenantId": "t"})).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    client
}

fn closed(client: &WsClient, id: &str) -> bool {
    let last = client.messages(id).last().cloned().unwrap_or(Value::Null);
    last["type"] == "error" && last["message"] == "NOT_LOGGED_IN"
}

async fn wait_closed(client: &WsClient, id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !closed(client, id) {
        assert!(std::time::Instant::now() < deadline, "the live subscription did not close");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn emergency_rotation_rejects_old_tokens_and_revokes_everyone() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let scene = scene();
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "usr_a", "ana@x.test").await;
    let (key_id, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;

    // One token of a key that is already in its normal overlap, two of the current key.
    let (_, oldest) = seed_session(&server, "usr_b", "refresh-incident-b-0001").await;
    server.engine.rotate_signing_key().await.unwrap();
    let signed = sign_in(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(signed.status, 200, "{}", signed.text);
    let access_a = signed.body["accessToken"].as_str().unwrap().to_string();
    let refresh_a = signed.body["refreshToken"].as_str().unwrap().to_string();
    let (_, access_c) = seed_session(&server, "usr_c", "refresh-incident-c-0001").await;
    let old = [oldest, access_a, access_c];
    let old_kids: BTreeSet<String> = old.iter().map(|token| kid_of(token)).collect();
    assert_eq!(old_kids.len(), 2);
    for token in &old {
        assert_eq!(whoami(&base, token).await.status, 200, "it was good before the rotation");
    }
    // Another engine on the same database, as in a deployment with several processes.
    let other = server.boot_again(&scene.path, Mode::Enforce, ScenesSource::Dir).await.unwrap();
    other.auth().verify(&old[1]).await.unwrap();
    let tabs = [
        subscribed(&server.url, &old[0], "s0").await,
        subscribed(&server.url, &old[1], "s1").await,
        subscribed(&server.url, &old[2], "s2").await,
    ];

    let reply = post(&rotate_url(&base), &auth_key, "{}").await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    let kid = reply.body["kid"].as_str().unwrap().to_string();
    assert_eq!(
        reply.body,
        json!({"kid": kid, "previousKid": kid_of(&old[1]), "revokedSessions": 3})
    );
    assert!(!old_kids.contains(&kid));
    assert_eq!(reply.header("cache-control").as_deref(), Some("no-store"));

    // No overlap: the table and the JWKS hold the new key alone, and no process takes the old ones.
    assert_eq!(stored_kids(pool).await, [kid.as_str()]);
    assert_eq!(jwks_kids(&base).await, [kid.as_str()]);
    for token in &old {
        assert_eq!(server.engine.auth().verify(token).await, Err(AuthFail::Invalid));
        assert_eq!(other.auth().verify(token).await, Err(AuthFail::Invalid));
        assert_eq!(whoami(&base, token).await.status, 401);
        let socket = WsClient::connect_anonymous(&server.url).await.unwrap();
        let answer = socket.authenticate(Some(token)).await;
        assert!(answer.is_err() || answer.unwrap()["type"] == "error", "a new socket took an old token");
    }

    // Every session of every user, and their refresh tokens.
    assert_eq!(open_sessions(pool).await, 0);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_refresh_tokens").await, 0);
    assert_eq!(refresh(&base, &refresh_a).await.status, 401);

    // The live subscriptions end with the error, and a write after it does not reach them.
    let mut seen = Vec::new();
    for (i, tab) in tabs.iter().enumerate() {
        harness::settle_fanout(&server.engine, tab).await;
        let id = format!("s{i}");
        assert!(closed(tab, &id), "subscription {id} is still open");
        assert_eq!(tab.results(&id).len(), 1, "only the first result came");
        seen.push(tab.messages(&id).len());
    }
    let signed = sign_in(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(signed.status, 200, "{}", signed.text);
    let fresh = signed.body["accessToken"].as_str().unwrap().to_string();
    assert_eq!(kid_of(&fresh), kid);
    assert_eq!(whoami(&base, &fresh).await.status, 200);
    let tab = subscribed(&server.url, &fresh, "new").await;
    let added = tab.mutate("m1", "notes:add", json!({"tenantId": "t", "title": "after"})).await.unwrap();
    assert_eq!(added["type"], "mutation_ok", "{added}");
    harness::settle_fanout(&server.engine, &tab).await;
    assert_eq!(tab.results("new").len(), 2, "the new session is live");
    for (i, tab) in tabs.iter().enumerate() {
        harness::settle_fanout(&server.engine, tab).await;
        assert_eq!(tab.messages(&format!("s{i}")).len(), seen[i], "a cut subscription got data");
    }

    // The audit: who, how many and which keys. One `revocation` per session.
    let rotations = metas(pool, "key_rotation").await;
    assert_eq!(
        rotations.last().unwrap(),
        &json!({
            "actor": "vak", "key_id": key_id, "count": 3,
            "kid": kid, "previous_kid": kid_of(&old[1]), "mode": "emergency",
        })
    );
    assert_eq!(
        metas(pool, "admin_action").await,
        [json!({"actor": "vak", "key_id": key_id, "count": 3, "action": "keys_emergency_rotate"})]
    );
    assert_eq!(metas(pool, "revocation").await, vec![json!({"reason": "emergency_rotation"}); 3]);
    let users: Vec<String> =
        sqlx::query_scalar("SELECT user_id FROM auth_audit WHERE event = 'revocation' ORDER BY user_id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(users, ["usr_a", "usr_b", "usr_c"]);
    let everything: String = sqlx::query_scalar("SELECT string_agg(a::text, ' ') FROM auth_audit a").fetch_one(pool).await.unwrap();
    for secret in old.iter().chain([&refresh_a, &fresh, &auth_key]) {
        assert!(!everything.contains(secret.as_str()), "a credential is in the audit");
    }
    for text in ["BEGIN", "PRIVATE", TEST_MASTER_KEY, "ana@x.test"] {
        assert!(!everything.contains(text), "the audit carries secrets");
    }

    other.request_shutdown();
    other.pool().close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn emergency_rotation_refusals_change_nothing() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start(Some(&["password"])).await;
    let base = http_base(&server);
    let pool = server.pool();
    let (_, access) = seed_session(&server, "usr_a", "refresh-incident-a-0002").await;
    let (_, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    let (_, write_key) = admin_key(&server, "editor", "data:write").await;
    let before = stored_kids(pool).await;

    let url = rotate_url(&base);
    assert_eq!(post(&url, &write_key, "{}").await.status, 403);
    assert_eq!(post(&url, &access, "{}").await.status, 401);
    assert_eq!(send("POST", &url, None, Some(b"{}".to_vec()), &[]).await.status, 401);
    assert_eq!(post(&url, &auth_key, r#"{"dryRun":true}"#).await.status, 400);
    assert_eq!(get(&url, &auth_key).await.status, 405);
    // A master key that cannot open the current key would leave a key nobody can read. The engine
    // keeps the master key of its startup, so the stored key is the one that changes: it is
    // encrypted with another master key, as another deployment on this database would leave it.
    let original = stored_secret(pool).await;
    let foreign = reencrypted(&original, TEST_MASTER_KEY, WRONG_MASTER_KEY);
    store_secret(pool, &foreign).await;
    let wrong = post(&url, &auth_key, "{}").await;
    assert_eq!(wrong.status, 500, "{}", wrong.text);
    assert!(!wrong.dump().contains(WRONG_MASTER_KEY) && !wrong.dump().contains(TEST_MASTER_KEY));
    assert_eq!(stored_secret(pool).await, foreign, "the refused rotation touched the key");
    store_secret(pool, &original).await;
    // The CLI has no engine: it reads the environment.
    set_var("VITRAL_MASTER_KEY", WRONG_MASTER_KEY);
    let err = vitral::auth::emergency_rotate_signing_key(pool).await.unwrap_err();
    assert!(err.contains("could not decrypt") && !err.contains(WRONG_MASTER_KEY), "{err}");
    set_master_key();

    assert_eq!(stored_kids(pool).await, before);
    assert_eq!(open_sessions(pool).await, 1);
    assert_eq!(whoami(&base, &access).await.status, 200);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_audit WHERE event IN ('key_rotation', 'revocation')").await, 0);
    server.shutdown().await;
}

/// A sign-in that already wrote its session when the rotation starts does not survive it, and a
/// revocation of thousands of sessions is split into several commits.
#[tokio::test]
async fn emergency_rotation_waits_for_sign_ins_in_progress() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let (_scene, server) = start(Some(&["password"])).await;
    let base = http_base(&server);
    let pool = server.pool();
    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, expires_at) \
         SELECT 'many-' || g::text, 'usr_' || (g % 7)::text, now() + interval '30 days' FROM generate_series(1, 1500) g",
    )
    .execute(pool)
    .await
    .unwrap();
    let commits = count(pool, "SELECT count(*) FROM commits").await;

    let mut signing_in = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO auth_sessions (id, user_id, expires_at) VALUES ('late', 'usr_late', now() + interval '30 days')")
        .execute(&mut *signing_in)
        .await
        .unwrap();
    let url = rotate_url(&base);
    let rotation = tokio::spawn(async move { post(&url, ADMIN, "{}").await });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while count(
        pool,
        "SELECT count(*) FROM pg_locks WHERE relation = 'auth_sessions'::regclass AND mode = 'ShareRowExclusiveLock' AND NOT granted",
    )
    .await
        == 0
    {
        assert!(std::time::Instant::now() < deadline, "the rotation did not wait for the sign-in");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    signing_in.commit().await.unwrap();
    let reply = rotation.await.unwrap();
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.body["revokedSessions"], 1501);
    assert_eq!(open_sessions(pool).await, 0);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_audit WHERE event = 'revocation'").await, 1501);
    assert_eq!(count(pool, "SELECT count(*) FROM commits").await, commits + 2);
    assert_eq!(metas(pool, "key_rotation").await[0]["actor"], "admin_token");
    server.shutdown().await;
}

/// `vitral auth rotate-key [--emergency]` against a running engine. The CLI works on the `public`
/// schema, so the test has its own database.
#[tokio::test]
async fn cli_rotates_with_and_without_emergency() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    let url = std::env::var("DATABASE_URL").unwrap();
    let admin = vitral::db::admin_pool(&url).await.unwrap();
    let name = format!("vitral_incident_{}", ulid::Ulid::new().to_string().to_ascii_lowercase());
    sqlx::query(&format!("CREATE DATABASE {name}")).execute(&admin).await.unwrap();
    let mut own = reqwest::Url::parse(&url).unwrap();
    own.set_path(&name);
    let own = own.to_string();
    let run = {
        let own = own.clone();
        move |args: &'static [&'static str]| {
            let own = own.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    std::process::Command::new(env!("CARGO_BIN_EXE_vitral"))
                        .args(["auth", "rotate-key"])
                        .args(args)
                        .env("DATABASE_URL", own)
                        .output()
                        .unwrap()
                })
                .await
                .unwrap()
            }
        }
    };

    let scene = scene();
    let (pool, _) = vitral::db::pool_for(&own, "public").await.unwrap();
    let files = scene.path.join("files");
    std::fs::create_dir_all(&files).unwrap();
    let engine = Engine::boot_with(pool.clone(), &scene.path, false, files, Mode::Enforce).await.unwrap();
    let listener = vitral::server::serve(engine.clone(), "127.0.0.1:0").await.unwrap();
    let ws = format!("ws://127.0.0.1:{}/", listener.port);
    vitral::auth_session::create_session_with(
        &pool,
        vitral::auth_session::NewSession {
            user_id: "usr_a".into(),
            session_id: Some("sess-cli".into()),
            refresh_token: None,
            device: Default::default(),
        },
    )
    .await
    .unwrap();
    let old = engine.issue_access_token("usr_a", "sess-cli", &Default::default()).await.unwrap();
    let tab = subscribed(&ws, &old, "cli").await;

    for bad in [&["--emergancy"][..], &["--emergency", "now"][..]] {
        let out = run(bad).await;
        assert_eq!(out.status.code(), Some(1), "{bad:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("--emergency"));
    }
    assert_eq!(stored_kids(&pool).await, [kid_of(&old)], "a mistyped option rotated the key");

    // The normal rotation keeps the overlap and the sessions.
    let out = run(&[]).await;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let second = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert_eq!(stored_kids(&pool).await, [kid_of(&old), second.clone()]);
    engine.auth().verify(&old).await.unwrap();
    assert_eq!(open_sessions(&pool).await, 1);
    harness::settle_fanout(&engine, &tab).await;
    assert!(!closed(&tab, "cli"));

    let out = run(&["--emergency"]).await;
    let notes = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{notes}");
    let third = String::from_utf8(out.stdout).unwrap();
    let third = third.trim();
    assert!(notes.contains("1 sessions revoked") && notes.contains(&second) && !notes.contains("WARNING"), "{notes}");
    assert!(!notes.contains("BEGIN") && !notes.contains(TEST_MASTER_KEY));
    assert_eq!(stored_kids(&pool).await, [third.to_string()]);
    // The engine was not restarted and nobody asks it for a pass: the notification closes the tab.
    assert_eq!(engine.auth().verify(&old).await, Err(AuthFail::Invalid));
    wait_closed(&tab, "cli").await;
    let fresh = engine.issue_access_token("usr_a", "sess-cli", &Default::default()).await;
    assert!(fresh.is_err() || kid_of(&fresh.unwrap()) == third, "the engine still signs with an old key");
    let last = metas(&pool, "key_rotation").await.pop().unwrap();
    assert_eq!(last, json!({"actor": "cli", "count": 1, "kid": third, "previous_kid": second, "mode": "emergency"}));

    engine.request_shutdown();
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).execute(&admin).await.unwrap();
}
