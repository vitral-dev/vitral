//! Native auth: stable issuer, encrypted ES256 key, JWKS and rotation.
//! There is no sign-in. A native token only verifies if the session exists: these tests open it
//! with the internal helper. The test master key is the one from `tests/envvars.rs`.
#![allow(clippy::await_holding_lock)]

use std::path::PathBuf;
use std::sync::Arc;
use serde_json::{Map, Value, json};
use vitral::access::Mode;
use vitral::auth::{AuthConfig, AuthFail};
use vitral::harness::TestServer;
use vitral::subscribe::Engine;
use crate::support::{env_lock, set_master_key, TEST_MASTER_KEY};

const PROVIDER_ISS: &str = "https://idp.example";
const NATIVE_AUD: &str = "native-app";

const WHOAMI: &str = r#"
query("whoami", {
  access: { public: "native auth identity" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
"#;

const WITH_PROVIDER: &str = r#"{
  "native": { "applicationID": "native-app", "methods": ["password"], "createUser": "users:createFromAuth", "sendEmail": "email:sendAuthEmail" },
  "providers": [{ "issuer": "https://idp.example", "applicationID": "ext", "jwksJson": { "keys": [] } }],
  "allowedOrigins": ["https://app.test"]
}"#;

const NATIVE_ONLY: &str = r#"{
  "native": { "applicationID": "native-app" },
  "providers": [],
  "allowedOrigins": ["https://app.test"]
}"#;

fn clear_master_key() {
    unsafe { std::env::remove_var("VITRAL_MASTER_KEY") };
}

struct Scene {
    path: PathBuf,
}

impl Scene {
    fn new(config: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "vitral-auth-m2-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("whoami.ts"), WHOAMI).unwrap();
        Self { path }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct Schema {
    admin: sqlx::PgPool,
    pool: sqlx::PgPool,
    name: String,
    scene: Scene,
    file_root: PathBuf,
}

impl Schema {
    async fn create(config: &str) -> Self {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let admin = vitral::db::admin_pool(&url).await.unwrap();
        let name = vitral::db::schema_name();
        vitral::db::create_schema(&admin, &name).await.unwrap();
        let (pool, _) = vitral::db::pool_for_app(&url, &name, &name).await.unwrap();
        let file_root = std::env::temp_dir().join(format!("vitral-files-{name}"));
        std::fs::create_dir_all(&file_root).unwrap();
        Self { admin, pool, name, scene: Scene::new(config), file_root }
    }

    async fn boot(&self) -> Result<Arc<Engine>, String> {
        Engine::boot_with(self.pool.clone(), &self.scene.path, false, self.file_root.clone(), Mode::Enforce).await
    }
}

impl Drop for Schema {
    fn drop(&mut self) {
        let admin = self.admin.clone();
        let name = self.name.clone();
        let file_root = self.file_root.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = vitral::db::drop_schema(&admin, &name).await;
            });
        }
        let _ = std::fs::remove_dir_all(&file_root);
    }
}

async fn open_session(pool: &sqlx::PgPool, user: &str, sid: &str) {
    vitral::auth_session::create_session_with(
        pool,
        vitral::auth_session::NewSession {
            user_id: user.to_string(),
            session_id: Some(sid.to_string()),
            refresh_token: None,
            device: Default::default(),
        },
    )
    .await
    .expect("test session");
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

async fn get_jwks(base: &str) -> (u16, String, Option<String>) {
    let res = reqwest::Client::new()
        .get(format!("{base}/auth/.well-known/jwks.json"))
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let cache = res.headers().get("cache-control").and_then(|v| v.to_str().ok()).map(str::to_string);
    let body = res.text().await.unwrap();
    (status, body, cache)
}

async fn post_whoami(base: &str, token: &str) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{base}/api/query"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(json!({"path": "whoami"}).to_string())
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let body = serde_json::from_slice::<Value>(&res.bytes().await.unwrap()).unwrap_or(Value::Null);
    (status, body)
}

fn payload(token: &str) -> Value {
    use base64::Engine as _;
    let part = token.split('.').nth(1).unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part.trim_end_matches('='))
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn token_kid(token: &str) -> String {
    jsonwebtoken::decode_header(token).unwrap().kid.unwrap()
}

fn verify_with_jwks(jwks_body: &str, token: &str, iss: &str) -> Map<String, Value> {
    let set: jsonwebtoken::jwk::JwkSet = serde_json::from_str(jwks_body).unwrap();
    let kid = token_kid(token);
    let jwk = set.find(&kid).expect("the kid is in the JWKS body");
    let key = jsonwebtoken::DecodingKey::from_jwk(jwk).unwrap();
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::ES256);
    validation.set_issuer(&[iss]);
    validation.set_audience(&[NATIVE_AUD]);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    jsonwebtoken::decode(token, &key, &validation).unwrap().claims
}

fn assert_public_jwks(body: &str) {
    let value: Value = serde_json::from_str(body).unwrap();
    let keys = value["keys"].as_array().unwrap();
    assert!(!keys.is_empty());
    for key in keys {
        let obj = key.as_object().unwrap();
        for field in ["d", "k", "p", "q", "dp", "dq", "qi", "oth"] {
            assert!(!obj.contains_key(field), "{field}");
        }
        assert_eq!(obj["kty"], "EC");
        assert_eq!(obj["crv"], "P-256");
        assert_eq!(obj["alg"], "ES256");
        assert_eq!(obj["use"], "sig");
        assert!(obj["x"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(obj["y"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(obj["kid"].as_str().is_some_and(|s| !s.is_empty()));
    }
    assert!(!body.contains("BEGIN"));
    assert!(!body.contains("PRIVATE"));
}

struct KeyMaterial {
    issuer: String,
    kid: String,
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
    public_jwk: Value,
}

async fn read_current(pool: &sqlx::PgPool) -> KeyMaterial {
    let issuer: String = sqlx::query_scalar("SELECT issuer FROM auth_issuer WHERE id")
        .fetch_one(pool)
        .await
        .unwrap();
    let (kid, nonce, ciphertext, public_jwk): (String, Vec<u8>, Vec<u8>, sqlx::types::Json<Value>) =
        sqlx::query_as(
            "SELECT kid, private_key_nonce, private_key_ciphertext, public_jwk \
             FROM auth_signing_keys WHERE retired_at IS NULL",
        )
        .fetch_one(pool)
        .await
        .unwrap();
    KeyMaterial { issuer, kid, nonce, ciphertext, public_jwk: public_jwk.0 }
}

fn assert_ciphertext_is_not_pem(key: &KeyMaterial) {
    assert_eq!(key.nonce.len(), 12);
    assert!(key.ciphertext.len() > 16);
    assert!(!key.ciphertext.windows(5).any(|window| window == b"BEGIN"));
    assert!(!key.ciphertext.windows(7).any(|window| window == b"PRIVATE"));
    assert!(key.public_jwk.get("d").is_none());
    let master = vitral::envvars::parse_key(TEST_MASTER_KEY).unwrap();
    let pem = vitral::envvars::decrypt(&master, &key.kid, &key.nonce, &key.ciphertext).unwrap();
    assert!(pem.contains("BEGIN"));
    jsonwebtoken::EncodingKey::from_ec_pem(pem.as_bytes()).expect("PEM EC");
    drop(pem);
}

#[tokio::test]
async fn startup_creates_issuer_and_key_and_second_startup_keeps_them() {
    let _env = env_lock().lock().await;
    set_master_key();
    let schema = Schema::create(WITH_PROVIDER).await;
    let engine = schema.boot().await.unwrap();
    let first = read_current(&schema.pool).await;
    assert!(!first.issuer.contains('|'), "{}", first.issuer);
    assert_ne!(first.issuer, PROVIDER_ISS);
    assert_ciphertext_is_not_pem(&first);
    let currents: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_signing_keys WHERE retired_at IS NULL",
    )
    .fetch_one(&schema.pool)
    .await
    .unwrap();
    assert_eq!(currents, 1);
    engine.request_shutdown();
    drop(engine);

    let url = std::env::var("DATABASE_URL").unwrap();
    let (pool2, _) = vitral::db::pool_for_app(&url, &schema.name, &schema.name).await.unwrap();
    let engine2 = Engine::boot_with(pool2, &schema.scene.path, false, schema.file_root.clone(), Mode::Enforce)
        .await
        .unwrap();
    let second = read_current(engine2.pool()).await;
    assert_eq!(second.issuer, first.issuer);
    assert_eq!(second.kid, first.kid);
    let currents: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_signing_keys WHERE retired_at IS NULL",
    )
    .fetch_one(engine2.pool())
    .await
    .unwrap();
    assert_eq!(currents, 1);
    let issuers: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_issuer")
        .fetch_one(engine2.pool())
        .await
        .unwrap();
    assert_eq!(issuers, 1);
    engine2.request_shutdown();
}

#[tokio::test]
async fn public_jwks_and_native_token_without_provider() {
    let _env = env_lock().lock().await;
    set_master_key();
    let scene = Scene::new(WITH_PROVIDER);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let (status, body, cache) = get_jwks(&base).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(cache.as_deref(), Some("public, max-age=60"));
    assert_public_jwks(&body);

    let profile = json!({"email": "ana@x.test", "role": "admin"});
    let profile = profile.as_object().unwrap().clone();
    let err = server.engine.issue_access_token("", "sess-1", &profile).await.unwrap_err();
    assert!(err.contains("sub"), "{err}");
    let err = server.engine.issue_access_token("ana", "", &profile).await.unwrap_err();
    assert!(err.contains("sid"), "{err}");
    let token = server.engine.issue_access_token("ana", "sess-1", &profile).await.unwrap();
    open_session(server.pool(), "ana", "sess-1").await;
    let header = jsonwebtoken::decode_header(&token).unwrap();
    assert_eq!(header.alg, jsonwebtoken::Algorithm::ES256);
    let kid = header.kid.expect("kid");
    let claims = payload(&token);
    assert_eq!(claims["aud"], NATIVE_AUD);
    assert_eq!(claims["sub"], "ana");
    assert_eq!(claims["sid"], "sess-1");
    assert_eq!(claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(), 300);
    assert_ne!(claims["iss"].as_str().unwrap(), PROVIDER_ISS);
    assert!(!claims["iss"].as_str().unwrap().contains('|'));

    let identity = server.engine.auth().verify(&token).await.unwrap();
    assert_eq!(identity.value["subject"], "ana");
    assert_eq!(identity.value["issuer"], claims["iss"]);
    assert_eq!(
        identity.value["tokenIdentifier"],
        format!("{}|ana", claims["iss"].as_str().unwrap())
    );
    assert_eq!(identity.value["email"], "ana@x.test");
    assert!(identity.value.get("role").is_none(), "a claim outside IDENTITY_CLAIMS is not read");
    assert!(identity.value.get("sid").is_none());
    assert_eq!(identity.sid.as_deref(), Some("sess-1"));

    let (status, body_id) = post_whoami(&base, &token).await;
    assert_eq!(status, 200, "{body_id}");
    assert_eq!(body_id["value"]["subject"], "ana");
    assert_eq!(body_id["value"]["tokenIdentifier"], identity.value["tokenIdentifier"]);
    assert!(body_id["value"].get("sid").is_none(), "{body_id}");

    let external = verify_with_jwks(&body, &token, claims["iss"].as_str().unwrap());
    assert_eq!(external["sub"], "ana");
    assert_eq!(external["sid"], "sess-1");
    assert!(body.contains(&kid));
    assert_eq!(server.engine.auth().verify("not.a.jwt").await, Err(AuthFail::Invalid));
    server.shutdown().await;
}

#[tokio::test]
async fn rotate_keeps_previous_key_during_overlap() {
    let _env = env_lock().lock().await;
    set_master_key();
    let scene = Scene::new(NATIVE_ONLY);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let profile = Map::new();
    open_session(server.pool(), "ana", "sess-1").await;
    open_session(server.pool(), "ana", "sess-2").await;
    let old = server.engine.issue_access_token("ana", "sess-1", &profile).await.unwrap();
    let old_kid = token_kid(&old);
    let (status, body, _) = get_jwks(&base).await;
    assert_eq!(status, 200, "{body}");
    assert_public_jwks(&body);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["keys"].as_array().unwrap().len(), 1);

    let new_kid = server.engine.rotate_signing_key().await.unwrap();
    assert_ne!(new_kid, old_kid);
    let (status, body, _) = get_jwks(&base).await;
    assert_eq!(status, 200, "{body}");
    assert_public_jwks(&body);
    let keys = serde_json::from_str::<Value>(&body).unwrap();
    let kids: Vec<&str> = keys["keys"].as_array().unwrap().iter().filter_map(|k| k["kid"].as_str()).collect();
    assert!(kids.contains(&old_kid.as_str()), "{kids:?}");
    assert!(kids.contains(&new_kid.as_str()), "{kids:?}");
    assert_eq!(kids.len(), 2, "{kids:?}");
    server.engine.auth().verify(&old).await.unwrap();
    verify_with_jwks(&body, &old, payload(&old)["iss"].as_str().unwrap());
    let fresh = server.engine.issue_access_token("ana", "sess-2", &profile).await.unwrap();
    assert_eq!(token_kid(&fresh), new_kid);
    server.engine.auth().verify(&fresh).await.unwrap();

    let meta: Value = sqlx::query_scalar(
        "SELECT meta FROM auth_audit WHERE event = 'key_rotation' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(meta["kid"], new_kid);
    assert_eq!(meta["previous_kid"], old_kid);
    let meta_text = meta.to_string();
    assert!(!meta_text.contains("BEGIN"), "meta carries key material");
    assert!(!meta_text.contains("PRIVATE"), "meta carries key material");
    assert!(!meta_text.contains(TEST_MASTER_KEY), "meta carries the master key");

    sqlx::query("UPDATE auth_signing_keys SET retired_at = now() - interval '10 minutes' WHERE kid = $1")
        .bind(&old_kid)
        .execute(server.pool())
        .await
        .unwrap();
    let (_, body, _) = get_jwks(&base).await;
    assert!(body.contains(&old_kid), "10 min is still inside the overlap");
    server.engine.auth().verify(&old).await.unwrap();

    sqlx::query("UPDATE auth_signing_keys SET retired_at = now() - interval '2 hours' WHERE kid = $1")
        .bind(&old_kid)
        .execute(server.pool())
        .await
        .unwrap();
    let (_, body, _) = get_jwks(&base).await;
    assert!(!body.contains(&old_kid), "2 h falls outside the overlap");
    assert!(body.contains(&new_kid));
    assert_eq!(server.engine.auth().verify(&old).await, Err(AuthFail::Invalid));
    server.engine.auth().verify(&fresh).await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn rotate_with_other_master_key_does_not_touch_current() {
    let _env = env_lock().lock().await;
    set_master_key();
    let schema = Schema::create(NATIVE_ONLY).await;
    let engine = schema.boot().await.unwrap();
    let before = read_current(&schema.pool).await;
    let currents: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_signing_keys WHERE retired_at IS NULL",
    )
    .fetch_one(&schema.pool)
    .await
    .unwrap();
    assert_eq!(currents, 1);

    // 32 valid bytes, different from the key that encrypted the current one.
    const WRONG_MASTER_KEY: &str =
        "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
    unsafe { std::env::set_var("VITRAL_MASTER_KEY", WRONG_MASTER_KEY) };
    let err = vitral::auth::rotate_signing_key(&schema.pool).await.unwrap_err();
    assert!(err.contains("could not decrypt"), "{err}");
    assert!(!err.contains("BEGIN"), "{err}");
    assert!(!err.contains(TEST_MASTER_KEY), "{err}");
    assert!(!err.contains(WRONG_MASTER_KEY), "{err}");

    let currents_after: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_signing_keys WHERE retired_at IS NULL",
    )
    .fetch_one(&schema.pool)
    .await
    .unwrap();
    assert_eq!(currents_after, currents);
    let after = read_current(&schema.pool).await;
    assert_eq!(after.kid, before.kid);
    assert_eq!(after.nonce, before.nonce);
    assert_eq!(after.ciphertext, before.ciphertext);

    set_master_key();
    engine.request_shutdown();
}

#[tokio::test]
async fn without_master_key_native_remains_off() {
    let _env = env_lock().lock().await;
    clear_master_key();
    let scene = Scene::new(NATIVE_ONLY);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    assert!(server.engine.auth().native_requested());
    assert!(!server.engine.auth().enabled());
    let base = http_base(&server.url);
    let (status, body, _) = get_jwks(&base).await;
    assert_eq!(status, 404, "{body}");
    assert!(!body.contains("kty"));
    assert!(!body.contains("BEGIN"));
    assert!(!body.contains("PRIVATE"));
    let issuers: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_issuer")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let keys: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_signing_keys")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(issuers, 0);
    assert_eq!(keys, 0);
    let err = server.engine.issue_access_token("ana", "sess-1", &Map::new()).await.unwrap_err();
    assert!(err.contains("native auth is off"), "{err}");
    server.shutdown().await;
}

#[tokio::test]
async fn issuer_equal_to_provider_does_not_start() {
    let _env = env_lock().lock().await;
    set_master_key();
    let schema = Schema::create(WITH_PROVIDER).await;
    vitral::db::apply_schema(&schema.pool).await.unwrap();
    sqlx::query("INSERT INTO auth_issuer (issuer) VALUES ($1)")
        .bind(PROVIDER_ISS)
        .execute(&schema.pool)
        .await
        .unwrap();
    let err = match schema.boot().await {
        Err(err) => err,
        Ok(engine) => {
            engine.request_shutdown();
            panic!("a clashing issuer must not start");
        }
    };
    assert!(err.contains(PROVIDER_ISS), "{err}");
    assert!(err.contains("matches"), "{err}");
    assert!(err.contains("refusing to start"), "{err}");
    assert!(!err.contains("BEGIN"), "{err}");
    assert!(!err.contains(TEST_MASTER_KEY), "the error includes the master key");
    let keys: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_signing_keys")
        .fetch_one(&schema.pool)
        .await
        .unwrap();
    assert_eq!(keys, 0);
    let issuer: String = sqlx::query_scalar("SELECT issuer FROM auth_issuer")
        .fetch_one(&schema.pool)
        .await
        .unwrap();
    assert_eq!(issuer, PROVIDER_ISS);
}

#[tokio::test]
async fn issuer_with_pipe_does_not_start() {
    let _env = env_lock().lock().await;
    set_master_key();
    let schema = Schema::create(WITH_PROVIDER).await;
    vitral::db::apply_schema(&schema.pool).await.unwrap();
    let rejected = sqlx::query("INSERT INTO auth_issuer (issuer) VALUES ('bad|iss')")
        .execute(&schema.pool)
        .await
        .unwrap_err();
    let code = rejected.as_database_error().and_then(|db| db.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("23514"));
    sqlx::query("ALTER TABLE auth_issuer DROP CONSTRAINT auth_issuer_no_pipe")
        .execute(&schema.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO auth_issuer (issuer) VALUES ('bad|iss')")
        .execute(&schema.pool)
        .await
        .unwrap();
    let err = match schema.boot().await {
        Err(err) => err,
        Ok(engine) => {
            engine.request_shutdown();
            panic!("an issuer with | must not start");
        }
    };
    assert!(err.contains("cannot contain |"), "{err}");
    assert!(err.contains("refusing to start"), "{err}");
    let keys: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_signing_keys")
        .fetch_one(&schema.pool)
        .await
        .unwrap();
    assert_eq!(keys, 0);
}

#[tokio::test]
async fn parse_native_does_not_break_old_configs() {
    let old = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/auth.config.json"),
    )
    .unwrap();
    let cfg = AuthConfig::parse(&old).unwrap();
    assert!(cfg.enabled());
    assert!(!cfg.native_requested());

    let cfg = AuthConfig::parse(WITH_PROVIDER).unwrap();
    assert!(cfg.native_requested());
    assert!(cfg.enabled(), "the provider turns auth on even though native auth was not enabled");

    let cfg = AuthConfig::parse(NATIVE_ONLY).unwrap();
    assert!(cfg.native_requested());
    assert!(!cfg.enabled(), "not enabled and without providers, auth stays off");

    let cfg = AuthConfig::parse(
        r#"{"native":{"methods":["password"],"createUser":"users:createFromAuth","sendEmail":"email:sendAuthEmail"},"providers":[]}"#,
    )
    .unwrap();
    assert!(!cfg.native_requested());
    assert!(!cfg.enabled());
    assert!(cfg.password_method());
    assert_eq!(cfg.create_user_callback(), Some("users:createFromAuth"));
    assert_eq!(cfg.send_email_callback(), Some("email:sendAuthEmail"));
    assert!(AuthConfig::parse(r#"{"native":{"applicationID":"app","createUser":"no-colon"},"providers":[]}"#).is_err());

    assert!(AuthConfig::parse(r#"{"native":{"applicationId":"app"}}"#).is_err());
    assert!(AuthConfig::parse(
        r#"{"providers":[{"issuer":"https://idp.example","applicationID":"ext","jwksJson":{"keys":[]},"extra":true}]}"#
    )
    .is_err());
    // A top-level typo is rejected again (`deny_unknown_fields`). `native` is still valid.
    for typo in [
        r#"{"provider":[]}"#,
        r#"{"providers":[],"allowedOrigin":["https://app.test"]}"#,
        r#"{"natve":{"applicationID":"app"},"providers":[]}"#,
    ] {
        assert!(AuthConfig::parse(typo).is_err(), "{typo}");
    }
}
