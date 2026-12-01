#![allow(non_snake_case)]
//! End-user auth: JWT over HTTP and WebSocket, CORS, server keys, and internal functions.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use vitral::apikeys;
use vitral::auth::{AuthConfig, AuthFail};
use vitral::harness::{self, TestServer, WsClient};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn sign_with(pem_file: &str, kid: &str, claims: Value) -> String {
    let pem = std::fs::read(dir().join(pem_file)).unwrap();
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(kid.into());
    encode(&header, &claims, &EncodingKey::from_ec_pem(&pem).unwrap()).unwrap()
}

fn claims(sub: &str) -> Value {
    json!({"iss": "https://issuer.test", "aud": "vitral-test", "sub": sub,
           "exp": now() + 3600, "iat": now(), "email": format!("{sub}@x.test"),
           "name": "\"); throw new Error(\"injection\"); (\"___ARGS___"})
}

fn token(sub: &str) -> String {
    sign_with("test-key.pem", "k1", claims(sub))
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string()
}

async fn post(
    base: &str,
    path: &str,
    bearer: Option<&str>,
    origin: Option<&str>,
    body: Value,
) -> (u16, reqwest::header::HeaderMap, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{base}{path}"))
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(token) = bearer {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    if let Some(origin) = origin {
        req = req.header("origin", origin);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let body = serde_json::from_slice::<Value>(&res.bytes().await.unwrap()).unwrap_or(Value::Null);
    (status, headers, body)
}

#[tokio::test]
async fn jwt_verification() {
    let config = AuthConfig::load(&dir()).unwrap();
    assert!(config.enabled());
    let ok = config.verify(&token("ana")).await.unwrap();
    assert_eq!(ok.value["subject"], "ana");
    assert_eq!(ok.value["tokenIdentifier"], "https://issuer.test|ana");
    assert_eq!(ok.value["email"], "ana@x.test");
    assert!(ok.sid.is_none(), "a JWT without sid does not make one up");
    assert!(ok.value.get("sid").is_none());

    let mut with_sid = claims("ana");
    with_sid["sid"] = json!("sess-9");
    let kept = config.verify(&sign_with("test-key.pem", "k1", with_sid)).await.unwrap();
    assert_eq!(kept.sid.as_deref(), Some("sess-9"));
    assert!(kept.value.get("sid").is_none(), "sid does not enter what the scene sees");

    let mut empty_sid = claims("ana");
    empty_sid["sid"] = json!("");
    assert!(config.verify(&sign_with("test-key.pem", "k1", empty_sid)).await.unwrap().sid.is_none());
    let mut numeric_sid = claims("ana");
    numeric_sid["sid"] = json!(9);
    assert!(config.verify(&sign_with("test-key.pem", "k1", numeric_sid)).await.unwrap().sid.is_none());

    let mut bad_iss = claims("ana");
    bad_iss["iss"] = json!("https://other.test");
    let mut bad_aud = claims("ana");
    bad_aud["aud"] = json!("other-app");
    let mut expired = claims("ana");
    expired["exp"] = json!(now() - 3600);
    let mut no_sub = claims("ana");
    no_sub.as_object_mut().unwrap().remove("sub");
    for bad in [
        sign_with("test-key.pem", "k1", bad_iss),
        sign_with("test-key.pem", "k1", bad_aud),
        sign_with("test-key.pem", "k1", expired),
        sign_with("test-key.pem", "k1", no_sub),
        sign_with("other-key.pem", "k1", claims("ana")),
        sign_with("test-key.pem", "unknown", claims("ana")),
        "not.a.jwt".to_string(),
    ] {
        assert_eq!(config.verify(&bad).await, Err(AuthFail::Invalid));
    }
    // HS256 with the public key as the secret: algorithm confusion.
    let hs = encode(
        &{
            let mut h = Header::new(Algorithm::HS256);
            h.kid = Some("k1".into());
            h
        },
        &claims("ana"),
        &EncodingKey::from_secret(b"x"),
    )
    .unwrap();
    assert_eq!(config.verify(&hs).await, Err(AuthFail::Invalid));
    // alg none
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let none = format!(
        "{}.{}.",
        b64.encode(br#"{"alg":"none","kid":"k1"}"#),
        b64.encode(claims("ana").to_string())
    );
    assert_eq!(config.verify(&none).await, Err(AuthFail::Invalid));

    assert!(AuthConfig::parse(r#"{"providers":[],"allowedOrigins":["*"]}"#).is_err());
    assert!(!AuthConfig::default().enabled());
}

#[tokio::test]
async fn http_with_jwt_sees_identity_and_key_still_works() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let (status, _, body) = post(
        &base,
        "/api/query",
        Some(&token("ana")),
        None,
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"]["subject"], "ana");
    assert!(body["value"].get("sid").is_none(), "getUserIdentity does not return sid: {body}");
    let mut with_sid = claims("ana");
    with_sid["sid"] = json!("sess-9");
    let (status, _, body) = post(
        &base,
        "/api/query",
        Some(&sign_with("test-key.pem", "k1", with_sid)),
        None,
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"]["subject"], "ana");
    assert!(body["value"].get("sid").is_none(), "the internal sid does not reach the scene: {body}");
    // The claim with quotes and markers arrives intact: it neither breaks nor injects into the script.
    assert_eq!(body["value"]["name"], claims("ana")["name"]);

    let key = apikeys::create(server.pool(), "srv").await.unwrap();
    let (status, _, body) = post(
        &base,
        "/api/query",
        Some(&key.plaintext),
        None,
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"], Value::Null);

    let (status, _, body) = post(
        &base,
        "/api/query",
        Some("eyJ.bad.x"),
        None,
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(body["errorMessage"], "invalid token");
    let (status, _, _) = post(&base, "/api/query", None, None, json!({"path": "whoami"})).await;
    assert_eq!(status, 401);

    let (status, _, body) = post(
        &base,
        "/api/mutation",
        Some(&token("ana")),
        None,
        json!({"path": "addNote", "args": {"text": "hello"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"]["owner"], "https://issuer.test|ana");
    let (_, _, body) = post(
        &base,
        "/api/query",
        Some(&token("beto")),
        None,
        json!({"path": "myNotes"}),
    )
    .await;
    assert_eq!(body["value"], json!([]));
    server.shutdown().await;
}

#[tokio::test]
async fn cors_only_for_jwt_from_allowed_origin() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let client = reqwest::Client::new();
    let pre = client
        .request(reqwest::Method::OPTIONS, format!("{base}/api/query"))
        .header("origin", "https://app.test")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    assert_eq!(pre.status().as_u16(), 204);
    assert_eq!(
        pre.headers()["access-control-allow-origin"],
        "https://app.test"
    );
    let pre = client
        .request(reqwest::Method::OPTIONS, format!("{base}/api/query"))
        .header("origin", "https://bad.test")
        .send()
        .await
        .unwrap();
    assert_eq!(pre.status().as_u16(), 403);
    assert!(pre.headers().get("access-control-allow-origin").is_none());

    let (status, headers, body) = post(
        &base,
        "/api/query",
        Some(&token("ana")),
        Some("https://app.test"),
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(headers["access-control-allow-origin"], "https://app.test");
    let (status, _, _) = post(
        &base,
        "/api/query",
        Some(&token("ana")),
        Some("https://bad.test"),
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(status, 403);
    // The server key is not accepted from a browser, not even from an allowed origin.
    let key = apikeys::create(server.pool(), "srv").await.unwrap();
    let (status, _, _) = post(
        &base,
        "/api/query",
        Some(&key.plaintext),
        Some("https://app.test"),
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(status, 403);
    server.shutdown().await;
}

#[tokio::test]
async fn websocket_requires_credential() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let anon = WsClient::connect_anonymous(&server.url).await.unwrap();
    let reply = anon.subscribe("q1", "whoami", json!({})).await.unwrap();
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["message"], "not authenticated");
    let reply = anon
        .mutate("m1", "addNote", json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(reply["message"], "not authenticated");
    assert!(anon.authenticate(Some("vtk_fake")).await.is_err());
    assert!(anon.authenticate(Some("eyJ.bad.x")).await.is_err());
    let reply = anon.subscribe("q2", "whoami", json!({})).await.unwrap();
    assert_eq!(reply["message"], "not authenticated");

    // A browser from a foreign origin cannot open the socket.
    let mut req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        server.url.as_str(),
    )
    .unwrap();
    req.headers_mut()
        .insert("origin", "https://bad.test".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
    server.shutdown().await;
}

#[tokio::test]
async fn each_user_gets_own_result_and_does_not_share_run() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let ana = WsClient::connect_anonymous(&server.url).await.unwrap();
    let auth = ana.authenticate(Some(&token("ana"))).await.unwrap();
    assert_eq!(auth["identity"]["subject"], "ana");
    let beto = WsClient::connect_anonymous(&server.url).await.unwrap();
    beto.authenticate(Some(&token("beto"))).await.unwrap();

    let a = ana.subscribe("s", "myNotes", json!({})).await.unwrap();
    assert_eq!(a["result"], json!([]));
    let b = beto.subscribe("s", "myNotes", json!({})).await.unwrap();
    assert_eq!(b["result"], json!([]));

    let done = ana
        .mutate("m", "addNote", json!({"text": "from ana"}))
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    let pushed = ana
        .wait_result(
            "s",
            |msg| msg["result"].as_array().is_some_and(|a| a.len() == 1),
            Duration::from_secs(30),
        )
        .await
        .expect("ana did not receive the note");
    assert_eq!(
        pushed["result"][0]["text"],
        "from ana",
        "{:?}",
        ana.results("s")
    );
    // The same fanout that delivered to ana already sent (or decided not to send) beto's update.
    harness::settle_fanout(&server.engine, &beto).await;
    assert!(beto.results("s").iter().all(|r| r["result"] == json!([])));

    // Signing out leaves the connection without a credential.
    ana.authenticate(None).await.unwrap();
    let reply = ana.subscribe("s2", "whoami", json!({})).await.unwrap();
    assert_eq!(reply["message"], "not authenticated");
    server.shutdown().await;
}

#[tokio::test]
async fn internal_function_cannot_be_called_from_outside() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let key = apikeys::create(server.pool(), "srv").await.unwrap();
    let (status, _, body) = post(
        &base,
        "/api/mutation",
        Some(&key.plaintext),
        None,
        json!({"path": "secretWipe"}),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    let (status, _, _) = post(
        &base,
        "/api/query",
        Some(&key.plaintext),
        None,
        json!({"path": "secretRead"}),
    )
    .await;
    assert_eq!(status, 404);
    let ws = WsClient::connect(&server.url).await.unwrap();
    let reply = ws.mutate("m", "secretWipe", json!({})).await.unwrap();
    assert_eq!(reply["type"], "error");
    let reply = ws.subscribe("q", "secretRead", json!({})).await.unwrap();
    assert_eq!(reply["type"], "error");
    server.shutdown().await;
}

#[tokio::test]
async fn config_and_dangerous_headers() {
    let config = AuthConfig::load(&dir()).unwrap();
    // Unimplemented `crit`: rejected.
    let pem = std::fs::read(dir().join("test-key.pem")).unwrap();
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let good = token("ana");
    let mut parts: Vec<String> = good.split('.').map(str::to_string).collect();
    parts[0] = b64.encode(br#"{"alg":"ES256","kid":"k1","crit":["cnf"]}"#);
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let sig = jsonwebtoken::crypto::sign(
        signing_input.as_bytes(),
        &EncodingKey::from_ec_pem(&pem).unwrap(),
        Algorithm::ES256,
    )
    .unwrap();
    let crit = format!("{signing_input}.{sig}");
    assert_eq!(config.verify(&crit).await, Err(AuthFail::Invalid));

    assert!(AuthConfig::parse(r#"{"providers":[{"issuer":"https://a","applicationID":"x","jwks":"http://idp.example/jwks"}]}"#).is_err());
    assert!(AuthConfig::parse(r#"{"providers":[{"issuer":"https://a","applicationID":"x","jwks":"http://localhost:9/jwks"}]}"#).is_ok());
    assert!(AuthConfig::parse(r#"{"providers":[{"issuer":"https://a|b","applicationID":"x","jwks":"https://a/jwks"}]}"#).is_err());

    // A key marked `use: enc` does not verify signatures.
    let mut cfg: Value =
        serde_json::from_str(&std::fs::read_to_string(dir().join("auth.config.json")).unwrap())
            .unwrap();
    cfg["providers"][0]["jwksJson"]["keys"][0]["use"] = json!("enc");
    let enc_only = AuthConfig::parse(&cfg.to_string()).unwrap();
    assert_eq!(enc_only.verify(&token("ana")).await, Err(AuthFail::Invalid));
}

#[tokio::test]
async fn sign_out_cuts_subscriptions_and_revoked_key_stops_working() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let ana = WsClient::connect_anonymous(&server.url).await.unwrap();
    ana.authenticate(Some(&token("ana"))).await.unwrap();
    ana.subscribe("s", "myNotes", json!({})).await.unwrap();
    let writer = WsClient::connect_anonymous(&server.url).await.unwrap();
    writer.authenticate(Some(&token("ana"))).await.unwrap();
    assert_eq!(
        writer.subscribe("w", "myNotes", json!({})).await.unwrap()["result"],
        json!([])
    );
    // Signing out cuts ana's subscriptions before replying. The writer's stays.
    ana.authenticate(None).await.unwrap();
    let done = writer
        .mutate("m", "addNote", json!({"text": "after"}))
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    writer
        .wait_result(
            "w",
            |msg| msg["result"].as_array().is_some_and(|rows| rows.len() == 1),
            Duration::from_secs(30),
        )
        .await
        .expect("writer did not receive the note; the fanout did not run");
    harness::settle_fanout(&server.engine, &ana).await;
    assert_eq!(
        ana.results("s").len(),
        1,
        "kept receiving after signing out: {:?}",
        ana.results("s")
    );

    let key = apikeys::create(server.pool(), "rev").await.unwrap();
    let srv = WsClient::connect_anonymous(&server.url).await.unwrap();
    srv.authenticate(Some(&key.plaintext)).await.unwrap();
    let ok = srv.subscribe("q1", "whoami", json!({})).await.unwrap();
    assert_eq!(ok["type"], "result");
    // The LISTEN has to be up before revoking. If the NOTIFY goes out
    // while there is no connection yet, it is lost: that notice does not bump the counter
    // and the 30 s deadline cannot satisfy the test. The first successful
    // LISTEN leaves the generation > 0.
    let listen_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while server.engine.key_generation() == 0 {
        assert!(
            tokio::time::Instant::now() < listen_deadline,
            "the revocation LISTEN did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let notifies = server.engine.key_revocation_notifies();
    let generation = server.engine.key_generation();
    apikeys::revoke(server.pool(), "rev").await.unwrap();
    // The socket caches the validation. Only a `NOTIFY keys_revoked` bumps this counter
    // (reconnecting the LISTEN changes the generation, and the 30 s deadline changes nothing).
    // No other subscribe is sent until that happens: the time-based recheck cannot
    // satisfy the test.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while server.engine.key_revocation_notifies() == notifies {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the NOTIFY keys_revoked never arrived"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_ne!(
        server.engine.key_generation(),
        generation,
        "the NOTIFY did not invalidate the cached validation"
    );
    let denied = srv.subscribe("q2", "whoami", json!({})).await.unwrap();
    assert_eq!(denied["type"], "error", "{denied}");
    assert_eq!(denied["message"], "invalid key", "{denied}");
    server.shutdown().await;
}

#[tokio::test]
async fn proto_claim_does_not_change_identity_prototype() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let mut c = claims("u1");
    // `address` is an object claim that does reach the identity.
    c["address"] = json!({"__proto__": {"isAdmin": true}});
    let token = sign_with("test-key.pem", "k1", c);
    let ws = WsClient::connect(&server.url).await.unwrap();
    let a = ws.authenticate(Some(&token)).await.unwrap();
    assert_ne!(a["type"], "error", "{a}");
    let r = ws.subscribe("p", "claimProto", json!({})).await.unwrap();
    assert_eq!(r["result"]["isAdmin"], false, "{r}");
    assert_eq!(r["result"]["keys"], json!(["__proto__"]), "{r}");
    server.shutdown().await;
}

#[tokio::test]
async fn require_member_and_scoped_keys() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let q = |tenant: &str| json!({"path": "tenantSecret", "args": {"tenantId": tenant}});
    // A user without membership: rejected.
    let (_, _, body) = post(&base, "/api/query", Some(&token("ana")), None, q("A")).await;
    assert!(
        body["errorMessage"]
            .as_str()
            .unwrap_or("")
            .contains("no access"),
        "{body}"
    );
    let (status, _, body) = post(
        &base,
        "/api/mutation",
        Some(&token("ana")),
        None,
        json!({"path": "joinTenant", "args": {"tenantId": "A", "role": "viewer"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, _, body) = post(&base, "/api/query", Some(&token("ana")), None, q("A")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"]["ok"], "A");
    assert_eq!(body["value"]["server"], Value::Null);
    // A member of A does not see B; the role is enforced when requested.
    let (_, _, body) = post(&base, "/api/query", Some(&token("ana")), None, q("B")).await;
    assert!(
        body["errorMessage"]
            .as_str()
            .unwrap_or("")
            .contains("no access"),
        "{body}"
    );
    let (_, _, body) = post(
        &base,
        "/api/query",
        Some(&token("ana")),
        None,
        json!({"path": "tenantSecret", "args": {"tenantId": "A", "role": "admin"}}),
    )
    .await;
    assert!(
        body["errorMessage"]
            .as_str()
            .unwrap_or("")
            .contains("no access"),
        "{body}"
    );
    // Another user does not inherit ana's membership.
    let (_, _, body) = post(&base, "/api/query", Some(&token("beto")), None, q("A")).await;
    assert!(
        body["errorMessage"]
            .as_str()
            .unwrap_or("")
            .contains("no access"),
        "{body}"
    );

    // Project-wide key: passes; getUserIdentity stays null.
    let all = apikeys::create(server.pool(), "all").await.unwrap();
    let (status, _, body) = post(&base, "/api/query", Some(&all.plaintext), None, q("B")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"]["server"], json!({"tenantId": null}));
    assert_eq!(body["value"]["user"], false);
    // Key scoped to A: passes on A, not on B.
    let scoped = apikeys::create_scoped(server.pool(), "only-a", Some("A"))
        .await
        .unwrap();
    let (status, _, body) = post(&base, "/api/query", Some(&scoped.plaintext), None, q("A")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"]["server"], json!({"tenantId": "A"}));
    let (_, _, body) = post(&base, "/api/query", Some(&scoped.plaintext), None, q("B")).await;
    assert!(
        body["errorMessage"]
            .as_str()
            .unwrap_or("")
            .contains("no access"),
        "{body}"
    );
    // The key still has no user identity.
    let (_, _, body) = post(
        &base,
        "/api/query",
        Some(&scoped.plaintext),
        None,
        json!({"path": "whoami"}),
    )
    .await;
    assert_eq!(body["value"], Value::Null);
    server.shutdown().await;
}

async fn expect_result(c: &WsClient, id: &str, want: Value) {
    let got = c
        .wait_result(
            id,
            {
                let want = want.clone();
                move |msg| msg["result"] == want
            },
            Duration::from_secs(30),
        )
        .await;
    assert!(got.is_ok(), "{id} never reached {want}: {:?}", c.results(id));
}

#[tokio::test]
async fn fanout_shares_only_what_does_not_read_ctx_auth() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let ana = WsClient::connect_anonymous(&server.url).await.unwrap();
    ana.authenticate(Some(&token("ana"))).await.unwrap();
    let beto = WsClient::connect_anonymous(&server.url).await.unwrap();
    beto.authenticate(Some(&token("beto"))).await.unwrap();
    for c in [&ana, &beto] {
        let r = c.subscribe("all", "allNotes", json!({})).await.unwrap();
        assert_eq!(r["result"], json!(0), "{r}");
        assert_eq!(
            c.subscribe("some", "sometimes", json!({})).await.unwrap()["result"],
            Value::Null
        );
    }
    let shared_before = vitral::metrics::snapshot(json!({}))["counters"]["fanout_shared"]
        .as_u64()
        .unwrap_or(0);
    let done = ana
        .mutate("m", "addNote", json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    // The same for both: the fanout delivers the result, no guessing by the clock.
    expect_result(&ana, "all", json!(1)).await;
    expect_result(&beto, "all", json!(1)).await;
    // Now it reads ctx.auth: each gets their own, never the other's.
    expect_result(&ana, "some", json!("ana")).await;
    expect_result(&beto, "some", json!("beto")).await;
    assert!(
        ana.results("some")
            .iter()
            .all(|r| r["result"] != json!("beto"))
    );
    assert!(
        beto.results("some")
            .iter()
            .all(|r| r["result"] != json!("ana"))
    );
    let shared_after = vitral::metrics::snapshot(json!({}))["counters"]["fanout_shared"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        shared_after > shared_before,
        "allNotes should have re-run once for both"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn another_users_tenant_does_not_leak_scene_state() {
    async fn keep(c: &WsClient, id: &str, value: &str) -> Value {
        c.subscribe(id, "keep", json!({"tenantId": "t-ana", "value": value}))
            .await
            .unwrap()["result"]
            .clone()
    }
    let server = TestServer::start(&dir(), false).await.unwrap();
    let ana = WsClient::connect_anonymous(&server.url).await.unwrap();
    ana.authenticate(Some(&token("ana"))).await.unwrap();
    let beto = WsClient::connect_anonymous(&server.url).await.unwrap();
    beto.authenticate(Some(&token("beto"))).await.unwrap();
    assert_eq!(keep(&ana, "a1", "secret").await, json!(["secret"]));
    // Same isolate (back-to-back calls), same tenantId, another user: does not see "secret".
    assert_eq!(keep(&beto, "b1", "probe").await, json!(["probe"]));
    assert_eq!(keep(&ana, "a2", "other").await, json!(["secret", "other"]));
    server.shutdown().await;
}
