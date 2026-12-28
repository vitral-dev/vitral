//! Sessions, refresh, and liveness. There is no public sign-in: the tests use the internal helper.
//! The master key comes from `tests/it_auth/support.rs`. The plaintext refresh token is never printed.
#![allow(clippy::await_holding_lock)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use vitral::auth::AuthFail;
use vitral::auth_session::{self, NewSession, SessionErr};
use vitral::harness::{self, TestServer, WsClient};
use crate::support::{env_lock, set_master_key};

const CONFIG: &str = r#"{
  "native": { "applicationID": "native-app" },
  "providers": [],
  "allowedOrigins": ["https://app.test"]
}"#;

const SCENE: &str = r#"
query("whoami", {
  access: { public: "identity for the sessions test" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});

query("countNotes", {
  access: { public: "counts notes for the sessions test" },
  args: {},
  handler: async (ctx) => {
    const rows = await ctx.db.query("notes").where({ kind: "n" }).take(50).list();
    return rows.length;
  },
});

mutation("addNote", {
  access: { public: "inserts a note for the sessions test" },
  args: {},
  handler: async (ctx) => {
    const id = ctx.newId();
    await ctx.db.insert("notes", { id, kind: "n", tenantId: "t" });
    return id;
  },
});

mutation("ping", {
  access: { public: "echo for the sessions test" },
  args: {},
  handler: async () => "ok",
});
"#;

struct Scene {
    path: PathBuf,
}

impl Scene {
    fn with_config(config: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "vitral-auth-m3-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("session.ts"), SCENE).unwrap();
        Self { path }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string()
}

fn same_secret(left: &str, right: &str) -> bool {
    left == right
}

async fn xmin(pool: &sqlx::PgPool, sid: &str) -> String {
    sqlx::query_scalar("SELECT xmin::text FROM auth_sessions WHERE id = $1")
        .bind(sid)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn post_json(url: &str, origin: Option<&str>, bearer: Option<&str>, body: Option<Value>) -> (u16, Value) {
    let client = reqwest::Client::new();
    let mut req = client.post(url);
    if let Some(origin) = origin {
        req = req.header("origin", origin);
    }
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    if let Some(body) = body {
        req = req.header("content-type", "application/json").body(body.to_string());
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let bytes = res.bytes().await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn get_json(url: &str, origin: Option<&str>, bearer: Option<&str>) -> (u16, Value) {
    let client = reqwest::Client::new();
    let mut req = client.get(url);
    if let Some(origin) = origin {
        req = req.header("origin", origin);
    }
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let bytes = res.bytes().await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn error_text(body: &Value) -> &str {
    body.get("error")
        .or_else(|| body.get("errorMessage"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

async fn start() -> (Scene, TestServer) {
    start_with(CONFIG).await
}

async fn start_with(config: &str) -> (Scene, TestServer) {
    set_master_key();
    let scene = Scene::with_config(config);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    (scene, server)
}

/// `native` plus the provider from `tests/fixtures/auth` (same PEM and same JWKS).
fn config_with_provider() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/auth.config.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    value["native"] = json!({ "applicationID": "native-app" });
    value.to_string()
}

fn provider_token(sub: &str) -> String {
    let pem = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/test-key.pem"),
    )
    .unwrap();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some("k1".into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // The provider's own `sid` (Clerk). It is not a Vitral session.
    let claims = json!({
        "iss": "https://issuer.test",
        "aud": "vitral-test",
        "sub": sub,
        "sid": "clerk-sess",
        "exp": now + 3600,
        "iat": now,
    });
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ec_pem(&pem).unwrap(),
    )
    .unwrap()
}

async fn wait_entered(gap: &mut vitral::subscribe::SessionGap) {
    tokio::time::timeout(Duration::from_secs(10), gap.entered())
        .await
        .expect("the native query did not pause after seeing the open session");
}

#[tokio::test]
async fn session_access_does_not_carry_sid_in_get_user_identity() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let base = http_base(&server.url);
    let created = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let refreshed = server
        .engine
        .refresh_auth_token(created.refresh_token())
        .await
        .unwrap();
    let identity = server.engine.auth().verify(refreshed.access_token()).await.unwrap();
    assert_eq!(identity.value["subject"], "ana");
    assert!(identity.value.get("sid").is_none());
    assert_eq!(identity.sid.as_deref(), Some(created.session_id.as_str()));

    let (status, body) = post_json(
        &format!("{base}/api/query"),
        None,
        Some(refreshed.access_token()),
        Some(json!({"path": "whoami"})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&body));
    assert_eq!(body["value"]["subject"], "ana");
    assert!(body["value"].get("sid").is_none(), "getUserIdentity");

    let client = WsClient::connect_anonymous(&server.url).await.unwrap();
    let auth = client.authenticate(Some(refreshed.access_token())).await.unwrap();
    assert!(auth["identity"].get("sid").is_none(), "authenticated");
    assert_eq!(auth["identity"]["subject"], "ana");
    server.shutdown().await;
}

#[tokio::test]
async fn refresh_state_machine_and_spent_token_revokes() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let base = http_base(&server.url);
    let created = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let first_plain = created.refresh_token().to_string();
    let (status, body) = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": first_plain})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&body));
    let successor = body["refreshToken"].as_str().unwrap().to_string();
    let access = body["accessToken"].as_str().unwrap().to_string();
    assert!(!same_secret(&successor, &first_plain), "the first use did not rotate");
    let state: String = sqlx::query_scalar(
        "SELECT state FROM auth_refresh_tokens WHERE token_hash = $1",
    )
    .bind(auth_session::token_hash(&first_plain))
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(state, "redeemed");
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT successor_hash FROM auth_refresh_tokens WHERE session_id = $1 AND state = 'redeemed'",
    )
    .bind(&created.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(stored.as_deref(), Some(auth_session::token_hash(&successor).as_str()));

    let (status, again) = post_json(
        &format!("{base}/auth/token/refresh"),
        Some("https://app.test"),
        None,
        Some(json!({"refreshToken": first_plain})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&again));
    assert!(
        same_secret(again["refreshToken"].as_str().unwrap(), &successor),
        "the second use did not return the same successor"
    );
    server.engine.auth().verify(again["accessToken"].as_str().unwrap()).await.unwrap();

    sqlx::query(
        "UPDATE auth_refresh_tokens SET redeemed_at = now() - interval '6 seconds' \
         WHERE session_id = $1 AND state = 'redeemed'",
    )
    .bind(&created.session_id)
    .execute(server.pool())
    .await
    .unwrap();
    let (status, spent) = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": first_plain})),
    )
    .await;
    assert_eq!(status, 401, "{}", error_text(&spent));
    assert_eq!(error_text(&spent), "NOT_LOGGED_IN");
    let states: Vec<String> = sqlx::query_scalar(
        "SELECT state FROM auth_refresh_tokens WHERE session_id = $1",
    )
    .bind(&created.session_id)
    .fetch_all(server.pool())
    .await
    .unwrap();
    assert_eq!(states, vec!["spent".to_string()]);
    let revoked: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL FROM auth_sessions WHERE id = $1",
    )
    .bind(&created.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(revoked);
    assert_eq!(
        server.engine.auth().verify(&access).await,
        Err(AuthFail::NotLoggedIn),
        "the access token is still within exp but the session is not"
    );
    let (status, query) = post_json(
        &format!("{base}/api/query"),
        None,
        Some(&access),
        Some(json!({"path": "whoami"})),
    )
    .await;
    assert_eq!(status, 401, "{}", error_text(&query));
    assert_eq!(error_text(&query), "NOT_LOGGED_IN");

    let (status, again_spent) = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": first_plain})),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(error_text(&again_spent), "NOT_LOGGED_IN");
    let still: Vec<String> = sqlx::query_scalar(
        "SELECT state FROM auth_refresh_tokens WHERE session_id = $1",
    )
    .bind(&created.session_id)
    .fetch_all(server.pool())
    .await
    .unwrap();
    assert_eq!(still, vec!["spent".to_string()]);
    server.shutdown().await;
}

#[tokio::test]
async fn dropped_refresh_revokes_and_refresh_does_not_touch_row() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let quiet = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let before = xmin(server.pool(), &quiet.session_id).await;
    let stamp: (String, String, bool) = sqlx::query_as(
        "SELECT created_at::text, expires_at::text, revoked_at IS NULL FROM auth_sessions WHERE id = $1",
    )
    .bind(&quiet.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    let _ = server
        .engine
        .refresh_auth_token(quiet.refresh_token())
        .await
        .unwrap();
    assert_eq!(xmin(server.pool(), &quiet.session_id).await, before);
    let after: (String, String, bool) = sqlx::query_as(
        "SELECT created_at::text, expires_at::text, revoked_at IS NULL FROM auth_sessions WHERE id = $1",
    )
    .bind(&quiet.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(after, stamp);

    let client = WsClient::connect_anonymous(&server.url).await.unwrap();
    let access = server
        .engine
        .issue_access_token("ana", &quiet.session_id, &Default::default())
        .await
        .unwrap();
    client.authenticate(Some(&access)).await.unwrap();
    let first = client.subscribe("n", "countNotes", json!({})).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    harness::settle_fanout(&server.engine, &client).await;
    let seen = client.messages("n").len();
    let runs = server.fanout_count("countNotes");
    // The first refresh already rotated. This second one, within the grace period, does not write the session either.
    server
        .engine
        .refresh_auth_token(quiet.refresh_token())
        .await
        .expect("the grace period returns the same successor");
    assert_eq!(xmin(server.pool(), &quiet.session_id).await, before);
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.messages("n").len(), seen, "a refresh woke up liveness");
    assert_eq!(server.fanout_count("countNotes"), runs);

    let dropped = auth_session::create_session(server.pool(), "beto").await.unwrap();
    let plain = dropped.refresh_token().to_string();
    sqlx::query("UPDATE auth_refresh_tokens SET state = 'dropped' WHERE session_id = $1")
        .bind(&dropped.session_id)
        .execute(server.pool())
        .await
        .unwrap();
    let err = server.engine.refresh_auth_token(&plain).await.unwrap_err();
    assert_eq!(err, SessionErr::NotLoggedIn);
    let state: String = sqlx::query_scalar(
        "SELECT state FROM auth_refresh_tokens WHERE session_id = $1",
    )
    .bind(&dropped.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(state, "dropped");
    let revoked: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL FROM auth_sessions WHERE id = $1",
    )
    .bind(&dropped.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(revoked);
    server.shutdown().await;
}

#[tokio::test]
async fn refresh_session_lifetime_and_inactivity_caps() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let pool = server.pool();
    let created = auth_session::create_session(pool, "ana").await.unwrap();
    let in_window: bool = sqlx::query_scalar(
        "SELECT expires_at > now() + interval '29 days' AND expires_at < now() + interval '31 days' \
         FROM auth_sessions WHERE id = $1",
    )
    .bind(&created.session_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(in_window, "expires_at at 30 days");

    let _second = auth_session::issue_refresh_token(pool, &created.session_id).await.unwrap();
    let _third = auth_session::issue_refresh_token(pool, &created.session_id).await.unwrap();
    let err = auth_session::issue_refresh_token(pool, &created.session_id).await.unwrap_err();
    assert_eq!(err, SessionErr::TooManyRefresh);
    assert_eq!(err.message(), "too many outstanding refresh tokens");
    let issued: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_refresh_tokens WHERE session_id = $1 AND state = 'issued'",
    )
    .bind(&created.session_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(issued, 3);

    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, expires_at) \
         SELECT 'cap-' || g::text, 'lleno', now() + interval '30 days' FROM generate_series(1, 100) g",
    )
    .execute(pool)
    .await
    .unwrap();
    let err = auth_session::create_session(pool, "lleno").await.unwrap_err();
    assert_eq!(err, SessionErr::TooManySessions);
    assert_eq!(err.message(), "too many sessions");
    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, expires_at, revoked_at) \
         VALUES ('cap-revocada', 'casi', now() + interval '30 days', now())",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, expires_at) \
         SELECT 'casi-' || g::text, 'casi', now() + interval '30 days' FROM generate_series(1, 99) g",
    )
    .execute(pool)
    .await
    .unwrap();
    let room = auth_session::create_session(pool, "casi").await.unwrap();
    assert_eq!(room.user_id, "casi");
    let err = auth_session::create_session(pool, "casi").await.unwrap_err();
    assert_eq!(err, SessionErr::TooManySessions);

    let idle = auth_session::create_session(pool, "ocio").await.unwrap();
    sqlx::query(
        "UPDATE auth_refresh_tokens SET last_used = now() - interval '31 days' WHERE session_id = $1",
    )
    .bind(&idle.session_id)
    .execute(pool)
    .await
    .unwrap();
    let mark = xmin(pool, &idle.session_id).await;
    let err = server.engine.refresh_auth_token(idle.refresh_token()).await.unwrap_err();
    assert_eq!(err, SessionErr::Inactive);
    assert_eq!(err.message(), "session inactive");
    assert_eq!(xmin(pool, &idle.session_id).await, mark);
    let still: String = sqlx::query_scalar(
        "SELECT state FROM auth_refresh_tokens WHERE session_id = $1",
    )
    .bind(&idle.session_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(still, "issued");

    let old = auth_session::create_session(pool, "vieja").await.unwrap();
    let access = server
        .engine
        .issue_access_token("vieja", &old.session_id, &Default::default())
        .await
        .unwrap();
    sqlx::query("UPDATE auth_sessions SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(&old.session_id)
        .execute(pool)
        .await
        .unwrap();
    let mark = xmin(pool, &old.session_id).await;
    let err = server.engine.refresh_auth_token(old.refresh_token()).await.unwrap_err();
    assert_eq!(err, SessionErr::Inactive);
    assert_eq!(xmin(pool, &old.session_id).await, mark);
    assert_eq!(server.engine.auth().verify(&access).await, Err(AuthFail::NotLoggedIn));
    server.shutdown().await;
}

#[tokio::test]
async fn repeated_id_or_hash_is_23505() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let pool = server.pool();
    let first = auth_session::create_session_with(
        pool,
        NewSession {
            user_id: "ana".into(),
            session_id: Some("sess-dup".into()),
            refresh_token: Some("unique-test-refresh".into()),
            device: Default::default(),
        },
    )
    .await
    .unwrap();
    assert_eq!(first.session_id, "sess-dup");
    let err = auth_session::create_session_with(
        pool,
        NewSession {
            user_id: "ana".into(),
            session_id: Some("sess-dup".into()),
            refresh_token: None,
            device: Default::default(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err, SessionErr::DuplicateSession);
    assert_eq!(err.message(), "duplicate session (23505)");
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_sessions WHERE id = 'sess-dup'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(rows, 1);
    let err = auth_session::create_session_with(
        pool,
        NewSession {
            user_id: "beto".into(),
            session_id: Some("sess-other".into()),
            refresh_token: Some("unique-test-refresh".into()),
            device: Default::default(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err, SessionErr::DuplicateRefresh);
    assert_eq!(err.message(), "duplicate refresh (23505)");
    let other: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_sessions WHERE id = 'sess-other'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(other, 0, "the conflicting insert does not leave the session behind");
    server.shutdown().await;
}

#[tokio::test]
async fn signing_out_session_a_closes_tab_b_and_leaves_the_rest() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let base = http_base(&server.url);
    let session_a = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let session_b = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let access_a = server
        .engine
        .issue_access_token("ana", &session_a.session_id, &Default::default())
        .await
        .unwrap();
    let access_b = server
        .engine
        .issue_access_token("ana", &session_b.session_id, &Default::default())
        .await
        .unwrap();

    let tab_a = WsClient::connect_anonymous(&server.url).await.unwrap();
    tab_a.authenticate(Some(&access_a)).await.unwrap();
    let tab_b = WsClient::connect_anonymous(&server.url).await.unwrap();
    tab_b.authenticate(Some(&access_a)).await.unwrap();
    let other = WsClient::connect_anonymous(&server.url).await.unwrap();
    other.authenticate(Some(&access_b)).await.unwrap();
    let server_key = WsClient::connect(&server.url).await.unwrap();
    for (client, id) in [(&tab_a, "a"), (&tab_b, "b"), (&other, "o"), (&server_key, "k")] {
        let first = client.subscribe(id, "countNotes", json!({})).await.unwrap();
        assert_eq!(first["type"], "result", "{id} {first}");
    }
    for client in [&tab_a, &tab_b, &other, &server_key] {
        harness::settle_fanout(&server.engine, client).await;
    }
    let seen_o = other.messages("o").len();
    let seen_k = server_key.messages("k").len();

    let (status, body) = post_json(
        &format!("{base}/auth/sign-out"),
        Some("https://app.test"),
        Some(&access_a),
        None,
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&body));
    assert_eq!(body["ok"], true);

    harness::settle_fanout(&server.engine, &tab_a).await;
    harness::settle_fanout(&server.engine, &tab_b).await;
    harness::settle_fanout(&server.engine, &other).await;
    harness::settle_fanout(&server.engine, &server_key).await;
    for (client, id) in [(&tab_a, "a"), (&tab_b, "b")] {
        let last = client.messages(id).last().cloned().unwrap_or(Value::Null);
        assert_eq!(last["type"], "error", "{id} {last}");
        assert_eq!(last["message"], "NOT_LOGGED_IN", "{id}");
    }
    assert_eq!(other.messages("o").len(), seen_o, "the other session moved");
    assert_eq!(server_key.messages("k").len(), seen_k, "the server key moved");
    assert!(
        other.messages("o").iter().all(|msg| msg["message"] != "NOT_LOGGED_IN"),
        "the other session received the sign-out"
    );

    let (status, query) = post_json(
        &format!("{base}/api/query"),
        None,
        Some(&access_a),
        Some(json!({"path": "whoami"})),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(error_text(&query), "NOT_LOGGED_IN");
    let mutated = tab_a.mutate("m", "ping", json!({})).await.unwrap();
    assert_eq!(mutated["type"], "error", "{mutated}");
    assert_eq!(mutated["message"], "NOT_LOGGED_IN");
    let (status, again) = post_json(
        &format!("{base}/auth/sign-out"),
        None,
        Some(&access_a),
        None,
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(error_text(&again), "NOT_LOGGED_IN");

    let (status, listed) = get_json(
        &format!("{base}/auth/sessions"),
        None,
        Some(&access_b),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&listed));
    let ids: Vec<&str> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, vec![session_b.session_id.as_str()]);
    assert!(!listed.to_string().contains("token_hash"));

    let stranger = auth_session::create_session(server.pool(), "beto").await.unwrap();
    let (status, missing) = post_json(
        &format!("{base}/auth/sessions/revoke"),
        None,
        Some(&access_b),
        Some(json!({"sessionId": stranger.session_id})),
    )
    .await;
    assert_eq!(status, 404, "{}", error_text(&missing));
    assert_eq!(error_text(&missing), "session not found");
    let still: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NULL FROM auth_sessions WHERE id = $1",
    )
    .bind(&stranger.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(still);

    let extra = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let access_extra = server
        .engine
        .issue_access_token("ana", &extra.session_id, &Default::default())
        .await
        .unwrap();
    let (status, once) = post_json(
        &format!("{base}/auth/sessions/revoke"),
        None,
        Some(&access_b),
        Some(json!({"sessionId": extra.session_id})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&once));
    let (status, twice) = post_json(
        &format!("{base}/auth/sessions/revoke"),
        None,
        Some(&access_b),
        Some(json!({"sessionId": extra.session_id})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&twice));
    assert_eq!(
        server.engine.auth().verify(&access_extra).await,
        Err(AuthFail::NotLoggedIn)
    );

    let (status, ok) = post_json(
        &format!("{base}/auth/sessions/revoke"),
        Some("https://app.test"),
        Some(&access_b),
        Some(json!({"sessionId": session_b.session_id})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&ok));
    let (status, second) = post_json(
        &format!("{base}/auth/sessions/revoke"),
        None,
        Some(&access_b),
        Some(json!({"sessionId": session_b.session_id})),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(error_text(&second), "NOT_LOGGED_IN");

    let (status, forbidden) = post_json(
        &format!("{base}/auth/token/refresh"),
        Some("https://evil.test"),
        None,
        Some(json!({"refreshToken": "does-not-matter"})),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(error_text(&forbidden), "origin not allowed");
    let (status, jwks) = get_json(&format!("{base}/auth/.well-known/jwks.json"), None, None).await;
    assert_eq!(status, 200, "{jwks}");
    server.shutdown().await;
}

#[tokio::test]
async fn two_sessions_of_the_same_user_do_not_share_an_execution() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let left = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let right = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let access_left = server
        .engine
        .issue_access_token("ana", &left.session_id, &Default::default())
        .await
        .unwrap();
    let access_right = server
        .engine
        .issue_access_token("ana", &right.session_id, &Default::default())
        .await
        .unwrap();
    let a = WsClient::connect_anonymous(&server.url).await.unwrap();
    a.authenticate(Some(&access_left)).await.unwrap();
    let b = WsClient::connect_anonymous(&server.url).await.unwrap();
    b.authenticate(Some(&access_right)).await.unwrap();
    assert_eq!(
        a.subscribe("n", "countNotes", json!({})).await.unwrap()["result"],
        json!(0)
    );
    assert_eq!(
        b.subscribe("n", "countNotes", json!({})).await.unwrap()["result"],
        json!(0)
    );
    let before = server.fanout_count("countNotes");
    let done = a.mutate("m", "addNote", json!({})).await.unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    a.wait_result(
        "n",
        |msg| msg["result"] == json!(1),
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    b.wait_result(
        "n",
        |msg| msg["result"] == json!(1),
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    assert_eq!(
        server.fanout_count("countNotes") - before,
        2,
        "the two sessions shared an execution"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn provider_jwt_with_same_sub_does_not_touch_native_session() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&config_with_provider()).await;
    let base = http_base(&server.url);
    let created = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let access = server
        .engine
        .issue_access_token("ana", &created.session_id, &Default::default())
        .await
        .unwrap();
    let provider = provider_token("ana");

    let (status, who) = post_json(
        &format!("{base}/api/query"),
        None,
        Some(&provider),
        Some(json!({"path": "whoami"})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&who));
    assert_eq!(who["value"]["subject"], "ana");
    assert!(who["value"].get("sid").is_none(), "getUserIdentity");

    let (status, listed) = get_json(&format!("{base}/auth/sessions"), None, Some(&provider)).await;
    assert_eq!(status, 401, "{listed}");
    assert_eq!(error_text(&listed), "invalid token");
    assert!(
        !listed.to_string().contains(&created.session_id),
        "listed the native session: {listed}"
    );

    let (status, revoked) = post_json(
        &format!("{base}/auth/sessions/revoke"),
        None,
        Some(&provider),
        Some(json!({"sessionId": created.session_id})),
    )
    .await;
    assert_eq!(status, 401, "{revoked}");
    assert_eq!(error_text(&revoked), "invalid token");

    let (status, signed_out) = post_json(
        &format!("{base}/auth/sign-out"),
        None,
        Some(&provider),
        None,
    )
    .await;
    assert_eq!(status, 401, "{signed_out}");
    assert_eq!(error_text(&signed_out), "invalid token");

    let open: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NULL FROM auth_sessions WHERE id = $1",
    )
    .bind(&created.session_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(open, "the provider revoked the native session");

    let (status, own) = get_json(&format!("{base}/auth/sessions"), None, Some(&access)).await;
    assert_eq!(status, 200, "{}", error_text(&own));
    let ids: Vec<&str> = own["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, vec![created.session_id.as_str()]);
    server.shutdown().await;
}

/// The pause only exists under `debug_assertions` (the `cargo test` profile). The revocation
/// commits after the first read and before the snapshot: without the second read,
/// `visto` would end up at that commit or beyond.
#[tokio::test]
async fn revoking_between_read_and_snapshot_does_not_register_subscription() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let session = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let access = server
        .engine
        .issue_access_token("ana", &session.session_id, &Default::default())
        .await
        .unwrap();
    let client = Arc::new(WsClient::connect_anonymous(&server.url).await.unwrap());
    client.authenticate(Some(&access)).await.unwrap();

    let mut gap = vitral::subscribe::arm_session_gap();
    let worker = Arc::clone(&client);
    let pending = tokio::spawn(async move { worker.subscribe("s", "countNotes", json!({})).await });
    wait_entered(&mut gap).await;
    server
        .engine
        .revoke_user_session("ana", &session.session_id)
        .await
        .unwrap();
    gap.release();

    let msg = pending.await.unwrap().unwrap();
    assert_eq!(msg["type"], "error", "{msg}");
    assert_eq!(msg["message"], "NOT_LOGGED_IN");
    assert!(client.results("s").is_empty(), "the snapshot was delivered: {msg}");

    let before = client.messages("s").len();
    let writer = WsClient::connect(&server.url).await.unwrap();
    let noted = writer.mutate("m", "addNote", json!({})).await.unwrap();
    assert_eq!(noted["type"], "mutation_ok", "{noted}");
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(
        client.messages("s").len(),
        before,
        "the subscription stayed alive: {:?}",
        client.messages("s")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn revoking_between_read_and_fanout_does_not_deliver() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let session = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let access = server
        .engine
        .issue_access_token("ana", &session.session_id, &Default::default())
        .await
        .unwrap();
    let client = WsClient::connect_anonymous(&server.url).await.unwrap();
    client.authenticate(Some(&access)).await.unwrap();
    let first = client.subscribe("n", "countNotes", json!({})).await.unwrap();
    assert_eq!(first["result"], json!(0), "{first}");
    harness::settle_fanout(&server.engine, &client).await;

    let mut gap = vitral::subscribe::arm_session_gap();
    let done = client.mutate("m", "addNote", json!({})).await.unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    server.engine.schedule_drain();
    wait_entered(&mut gap).await;
    server
        .engine
        .revoke_user_session("ana", &session.session_id)
        .await
        .unwrap();
    gap.release();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let msgs = client.messages("n");
        if msgs.iter().any(|msg| msg["message"] == "NOT_LOGGED_IN") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "NOT_LOGGED_IN did not arrive: {msgs:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        client.results("n").iter().all(|msg| msg["result"] != json!(1)),
        "the fanout delivered the snapshot taken after the revocation: {:?}",
        client.results("n")
    );

    let before = client.messages("n").len();
    let writer = WsClient::connect(&server.url).await.unwrap();
    let again = writer.mutate("m2", "addNote", json!({})).await.unwrap();
    assert_eq!(again["type"], "mutation_ok", "{again}");
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(
        client.messages("n").len(),
        before,
        "the subscription stayed alive: {:?}",
        client.messages("n")
    );
    server.shutdown().await;
}

async fn whoami_value(base: &str, access: &str) -> Value {
    let (status, body) = post_json(
        &format!("{base}/api/query"),
        None,
        Some(access),
        Some(json!({"path": "whoami"})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&body));
    body["value"].clone()
}

/// E1: the access token issued by a refresh (and by the replay within the grace period) carries the
/// user's verified email and `email_verified: true`; without a verified email, neither. `amr` and
/// `auth_time` are still not copied.
#[tokio::test]
async fn refresh_keeps_the_verified_email() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let base = http_base(&server.url);
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ('ana@example.test', 'ana')")
        .execute(server.pool())
        .await
        .unwrap();
    let created = auth_session::create_session(server.pool(), "ana").await.unwrap();
    let first = created.refresh_token().to_string();

    let (status, body) = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": first})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&body));
    let me = whoami_value(&base, body["accessToken"].as_str().unwrap()).await;
    assert_eq!(me["subject"], "ana");
    assert_eq!(me["email"], "ana@example.test");
    assert_eq!(me["emailVerified"], true);
    assert!(me.get("amr").is_none() && me.get("auth_time").is_none(), "{me}");

    // The same refresh within the grace period: the same successor, and the access token also carries the email.
    let (status, again) = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": first})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&again));
    assert!(same_secret(
        again["refreshToken"].as_str().unwrap(),
        body["refreshToken"].as_str().unwrap()
    ));
    let me = whoami_value(&base, again["accessToken"].as_str().unwrap()).await;
    assert_eq!(me["email"], "ana@example.test");
    assert_eq!(me["emailVerified"], true);

    // A user without a verified email: neither `email` nor `emailVerified`.
    let other = auth_session::create_session(server.pool(), "beto").await.unwrap();
    let (status, body) = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": other.refresh_token()})),
    )
    .await;
    assert_eq!(status, 200, "{}", error_text(&body));
    let me = whoami_value(&base, body["accessToken"].as_str().unwrap()).await;
    assert_eq!(me["subject"], "beto");
    assert!(me.get("email").is_none() && me.get("emailVerified").is_none(), "{me}");
    server.shutdown().await;
}

/// A token whose subject does not own its session is not logged in, wherever liveness is read.
#[tokio::test]
async fn token_of_another_users_session_is_not_logged_in() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start().await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let theirs = auth_session::create_session(pool, "beto").await.unwrap();
    let forged = server.engine.issue_access_token("ana", &theirs.session_id, &Default::default()).await.unwrap();
    let valid = server.engine.issue_access_token("beto", &theirs.session_id, &Default::default()).await.unwrap();

    assert_eq!(server.engine.auth().verify(&forged).await, Err(AuthFail::NotLoggedIn));
    let query = Some(json!({"path": "whoami"}));
    let (status, body) = post_json(&format!("{base}/api/query"), None, Some(&forged), query).await;
    assert_eq!(status, 401);
    assert_eq!(error_text(&body), "NOT_LOGGED_IN");
    let (status, body) = post_json(&format!("{base}/auth/sign-out"), None, Some(&forged), None).await;
    assert_eq!(status, 401);
    assert_eq!(error_text(&body), "NOT_LOGGED_IN");
    let socket = WsClient::connect_anonymous(&server.url).await.unwrap();
    assert_eq!(socket.authenticate(Some(&forged)).await.unwrap_err(), "NOT_LOGGED_IN");
    assert!(server.engine.auth().verify(&valid).await.is_ok(), "the owner's session closed");

    // A socket that already authenticated reads the owner again on every call and every push.
    let live = WsClient::connect_anonymous(&server.url).await.unwrap();
    live.authenticate(Some(&valid)).await.unwrap();
    assert_eq!(live.subscribe("n", "countNotes", json!({})).await.unwrap()["result"], 0);
    harness::settle_fanout(&server.engine, &live).await;
    sqlx::query("UPDATE auth_sessions SET user_id = 'ana' WHERE id = $1")
        .bind(&theirs.session_id)
        .execute(pool)
        .await
        .unwrap();
    let mutated = live.mutate("m", "ping", json!({})).await.unwrap();
    assert_eq!(mutated["message"], "NOT_LOGGED_IN");
    let key = WsClient::connect(&server.url).await.unwrap();
    assert_eq!(key.mutate("a", "addNote", json!({})).await.unwrap()["type"], "mutation_ok");
    harness::settle_fanout(&server.engine, &live).await;
    let last = live.messages("n").last().cloned().unwrap_or(Value::Null);
    assert_eq!(last["message"], "NOT_LOGGED_IN", "{last}");
    server.shutdown().await;
}
