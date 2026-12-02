//! `POST /api/action`: a client runs a public action, after the same access gate a mutation gets.
//! The Node tier has its own tests in `tests/deploy.rs` (it needs a deploy).

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use vitral::access::Mode;
use vitral::apikeys;
use vitral::harness::TestServer;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/actions")
}

async fn post(server: &TestServer, key: Option<&str>, body: Value) -> (u16, Value) {
    let base = server.url.replacen("ws://", "http://", 1);
    let mut req = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
        .post(format!("{}/api/action", base.trim_end_matches('/')))
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn call(path: &str, args: Value) -> Value {
    json!({ "path": path, "args": args, "format": "json" })
}

fn message(body: &Value) -> &str {
    body["errorMessage"].as_str().unwrap_or("")
}

#[tokio::test]
async fn a_client_runs_a_public_action_after_its_access_gate() {
    // `warn`: the fixture has an action without `access`, which `enforce` would not start.
    let server = TestServer::start_with(&dir(), false, Mode::Warn)
        .await
        .unwrap();
    let project = apikeys::create(server.pool(), "project").await.unwrap();
    let scoped = apikeys::create_scoped(server.pool(), "scoped", Some("A"))
        .await
        .unwrap();
    let project = project.plaintext.as_str();
    let scoped = scoped.plaintext.as_str();
    let hi = || call("whoAmI", json!({ "text": "hi" }));

    // The handler runs as its caller and its value comes back, checked against `returns`. An action
    // is not a transaction: there is no `commit`.
    let (status, body) = post(&server, Some(project), hi()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "success");
    assert_eq!(body["value"], json!({ "text": "hi", "kind": "server" }));
    assert!(body.get("commit").is_none(), "{body}");

    // `access: "project"`: a key scoped to a tenant does not pass, and the handler does not run.
    let (status, body) = post(&server, Some(scoped), hi()).await;
    assert_eq!((status, message(&body)), (400, "no access"), "{body}");

    // `access: "server"` with a tenant: its own tenant passes, another one does not.
    let own = call("tenantEcho", json!({ "tenantId": "A" }));
    let (status, body) = post(&server, Some(scoped), own).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["value"], json!({ "tenantId": "A" }));
    let other = call("tenantEcho", json!({ "tenantId": "B" }));
    let (status, body) = post(&server, Some(scoped), other).await;
    assert_eq!((status, message(&body)), (400, "no access"), "{body}");

    // The credential comes first, as for queries and mutations.
    let (status, _) = post(&server, None, hi()).await;
    assert_eq!(status, 401);

    // `returns` is enforced, and an error the handler throws is the caller's.
    let (status, body) = post(&server, Some(project), call("badReturn", json!({}))).await;
    assert_eq!(status, 400, "{body}");
    assert!(message(&body).contains("returns"), "{body}");
    let (status, body) = post(&server, Some(project), call("failing", json!({}))).await;
    assert_eq!(status, 400, "{body}");
    assert!(message(&body).contains("boom"), "{body}");

    // What a client cannot call looks the way it does for queries: not registered, a wrong kind,
    // wrong arguments, or an action that declares no `access` (refused even in `warn`).
    let cases = [
        ("hidden", json!({}), 404, "function not registered: hidden"),
        ("nothing", json!({}), 404, "function not registered: nothing"),
        ("ping", json!({}), 400, "it is not an action"),
        ("whoAmI", json!({ "text": 1 }), 400, "text"),
        (
            "whoAmI",
            json!({ "text": "a", "extra": 1 }),
            400,
            "unexpected argument: extra",
        ),
        ("noAccess", json!({}), 400, "access not declared"),
    ];
    for (path, args, expected, text) in cases {
        let (status, body) = post(&server, Some(project), call(path, args)).await;
        assert_eq!(status, expected, "{path}: {body}");
        assert!(message(&body).contains(text), "{path}: {body}");
    }

    // Nothing is stored for a client's call: no job, no step.
    for table in ["jobs", "effects"] {
        let rows: i64 = sqlx::query_scalar(&format!("SELECT count(*)::bigint FROM {table}"))
            .fetch_one(server.pool())
            .await
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
    server.shutdown().await;
}
