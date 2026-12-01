#![allow(non_snake_case)]
//! Personal-app pattern: `tenantId` is the caller's `tokenIdentifier`, and a `requireSelf` helper
//! enforces it. `tests/fixtures/personal/app.ts` is that snippet.
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use vitral::harness::{TestServer, WsClient};

fn fixtures(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// JWT for `sub` signed with the test key from `tests/fixtures/auth` (the same `jwksJson`).
fn token(sub: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let claims = json!({"iss": "https://issuer.test", "aud": "vitral-test", "sub": sub,
                        "exp": now + 3600, "iat": now});
    let pem = std::fs::read(fixtures("auth").join("test-key.pem")).unwrap();
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".into());
    encode(&header, &claims, &EncodingKey::from_ec_pem(&pem).unwrap()).unwrap()
}

fn denied(reply: &Value) -> bool {
    reply["type"] == "error" && reply.to_string().contains("no access")
}

#[test]
fn personal_app_snippet_passes_lint() {
    let report = vitral::access_lint::check_dir(&fixtures("personal")).unwrap();
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert!(report.findings.is_empty(), "{:?}", report.findings);
}

#[tokio::test]
async fn each_user_only_touches_their_own_tenant() {
    let server = TestServer::start(&fixtures("personal"), false).await.unwrap();
    let ana_tenant = "https://issuer.test|ana";
    let beto_tenant = "https://issuer.test|beto";

    let ana = WsClient::connect_anonymous(&server.url).await.unwrap();
    ana.authenticate(Some(&token("ana"))).await.unwrap();
    let beto = WsClient::connect_anonymous(&server.url).await.unwrap();
    beto.authenticate(Some(&token("beto"))).await.unwrap();

    let added = ana.mutate("m1", "addMyNote", json!({"tenantId": ana_tenant, "text": "mine"})).await.unwrap();
    assert_eq!(added["type"], "mutation_ok", "{added}");
    let own = ana.subscribe("q1", "myNotes", json!({"tenantId": ana_tenant})).await.unwrap();
    assert_eq!(own["result"].as_array().map(Vec::len), Some(1), "{own}");

    // Beto can neither read nor write Ana's tenant, and his own stays empty.
    let read = beto.subscribe("q2", "myNotes", json!({"tenantId": ana_tenant})).await.unwrap();
    assert!(denied(&read), "{read}");
    let write = beto.mutate("m2", "addMyNote", json!({"tenantId": ana_tenant, "text": "intruder"})).await.unwrap();
    assert!(denied(&write), "{write}");
    let mine = beto.subscribe("q3", "myNotes", json!({"tenantId": beto_tenant})).await.unwrap();
    assert_eq!(mine["result"].as_array().map(Vec::len), Some(0), "{mine}");

    // A project key gets through. One scoped to another tenant does not. (`keys create --tenant`
    // only accepts `A-Z a-z 0-9 - _ .`: a tokenIdentifier doesn't fit, so a personal app has no
    // key scoped to a single user's tenant.)
    let project = vitral::apikeys::create_scoped(server.pool(), "project", None).await.unwrap();
    let scoped = vitral::apikeys::create_scoped(server.pool(), "other-tenant", Some("other")).await.unwrap();
    let all = WsClient::connect_anonymous(&server.url).await.unwrap();
    all.authenticate(Some(&project.plaintext)).await.unwrap();
    let ok = all.subscribe("q4", "myNotes", json!({"tenantId": ana_tenant})).await.unwrap();
    assert_eq!(ok["type"], "result", "{ok}");
    let only = WsClient::connect_anonymous(&server.url).await.unwrap();
    only.authenticate(Some(&scoped.plaintext)).await.unwrap();
    let no = only.subscribe("q5", "myNotes", json!({"tenantId": ana_tenant})).await.unwrap();
    assert!(denied(&no), "{no}");
}
