//! Security tests: SSRF, isolation between runs, memory, and bursts.

use std::path::PathBuf;
use std::time::Duration;

use vitral::harness::{TestServer, WsClient};
use serde_json::{Value, json};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sec")
}

fn base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

#[tokio::test]
async fn fetch_does_not_reach_internal_network() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let b = base(&server.url);
    for target in [
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/",
        "http://192.168.0.1/",
        "http://[::ffff:169.254.169.254]/",
        "http://[::ffff:10.0.0.1]/",
        "http://[fd00::1]/",
        "http://0.0.0.0/",
        "file:///etc/passwd",
    ] {
        let text = http
            .get(format!("{b}/http/fetch"))
            .query(&[("url", target)])
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let r: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        assert_eq!(r["ok"], false, "{target}: {r}");
        let msg = r["message"].as_str().unwrap_or("");
        assert!(msg.contains("not allowed") || msg.contains("only http"), "{target}: {r}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn args_with_proto_do_not_change_prototype() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.subscribe("p", "proto", json!({"x": {"__proto__": {"admin": true}}})).await.unwrap();
    assert_eq!(r["result"]["admin"], false, "{r}");
    assert_eq!(r["result"]["plain"], true, "{r}");
    assert_eq!(r["result"]["own"], json!(["__proto__"]), "{r}");
    server.shutdown().await;
}

#[tokio::test]
async fn globalthis_does_not_persist_between_calls() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    for i in 0..6 {
        let c = WsClient::connect(&server.url).await.unwrap();
        let r = c.subscribe(&format!("l{i}"), "leak", json!({})).await.unwrap();
        assert_eq!(r["result"], Value::Null, "call {i}: {r}");
        let ok = c.subscribe(&format!("o{i}"), "ok", json!({})).await.unwrap();
        assert_eq!(ok["result"], "[object Object]", "call {i}: {ok}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn memory_bomb_returns_error_and_server_keeps_running() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.subscribe("b", "bomb", json!({})).await.unwrap();
    assert_eq!(r["type"], "error", "{r}");
    let ok = c.subscribe("o", "ok", json!({})).await.unwrap();
    assert_eq!(ok["result"], "[object Object]", "{ok}");
    server.shutdown().await;
}

#[tokio::test]
async fn http_burst_does_not_open_unbounded_threads() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap();
    let b = base(&server.url);
    let mut tasks = Vec::new();
    for _ in 0..60 {
        let http = http.clone();
        let url = format!("{b}/http/slow");
        tasks.push(tokio::spawn(async move { http.get(url).send().await.map(|r| r.status().as_u16()) }));
    }
    let mut ok = 0;
    let mut busy = 0;
    for t in tasks {
        match t.await.unwrap().unwrap() {
            200 => ok += 1,
            429 | 503 => busy += 1,
            other => panic!("unexpected status {other}"),
        }
    }
    // With a per-route cap (8), most are rejected quickly instead of opening 60 threads.
    assert!((1..=40).contains(&ok), "ok={ok} busy={busy}");
    assert!(busy >= 20, "ok={ok} busy={busy}");
    let after = http.get(format!("{b}/http/slow")).send().await.unwrap();
    assert_eq!(after.status().as_u16(), 200);
    server.shutdown().await;
}

#[tokio::test]
async fn failing_op_does_not_leave_half_a_write() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.mutate("h", "halfWrite", json!({})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM documents WHERE table_name = 'vecs' ORDER BY id")
        .fetch_all(server.pool())
        .await
        .unwrap();
    assert_eq!(ids, vec!["v2".to_string()]);
    server.shutdown().await;
}

#[tokio::test]
async fn connections_have_statement_timeout() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let t: String = sqlx::query_scalar("SHOW statement_timeout").fetch_one(server.pool()).await.unwrap();
    assert_eq!(t, "30s");
    let scs: String = sqlx::query_scalar("SHOW standard_conforming_strings").fetch_one(server.pool()).await.unwrap();
    assert_eq!(scs, "on");
    server.shutdown().await;
}

#[tokio::test]
async fn get_patch_delete_and_storage_respect_tenant() {
    let server = TestServer::start(&dir(), true).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.mutate("t", "tenantProbe", json!({})).await.unwrap();
    let r = &r["result"];
    assert_eq!(r["getOther"], Value::Null, "{r}");
    assert_eq!(r["getOwn"], "secret", "{r}");
    assert!(r["patchOther"].as_str().unwrap().contains("does not exist"), "{r}");
    assert!(r["moveTenant"].as_str().unwrap().contains("tenantId"), "{r}");
    assert_eq!(r["sameTenant"], "ok", "{r}");
    assert!(r["deleteOther"].as_str().unwrap().contains("does not exist"), "{r}");
    assert_eq!(r["fileOther"], Value::Null, "{r}");
    assert_eq!(r["fileOwn"], true, "{r}");
    assert!(r["fileDeleteOther"].as_str().unwrap().contains("does not exist"), "{r}");
    assert_eq!(r["after"], "A", "{r}");
    server.shutdown().await;
}

async fn upload_file(server: &TestServer, c: &WsClient, ct: &str, body: &'static [u8]) -> String {
    let r = c.mutate("r", "reserveFile", json!({"tenantId": "A", "contentType": ct})).await.unwrap();
    let file_id = r["result"]["fileId"].as_str().unwrap().to_string();
    let token = r["result"]["token"].as_str().unwrap();
    let up = reqwest::Client::new()
        .post(format!("{}/files/{file_id}", base(&server.url)))
        .bearer_auth(token)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 201);
    file_id
}

#[tokio::test]
async fn signed_downloads_with_nosniff_and_attachment() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let html = upload_file(&server, &c, "text/html", b"<script>alert(1)</script>").await;
    let http = reqwest::Client::new();
    let b = base(&server.url);
    // getUrl respects the tenant.
    let other = c.subscribe("o", "fileUrl", json!({"fileId": html, "tenantId": "B"})).await.unwrap();
    assert_eq!(other["result"], Value::Null, "{other}");
    let own = c.subscribe("u", "fileUrl", json!({"fileId": html, "tenantId": "A"})).await.unwrap();
    let url = own["result"].as_str().unwrap().to_string();
    assert!(url.contains("sig=") && url.contains("exp="), "{url}");
    // Without a signature, the id and tenant are no longer enough to download it.
    let plain = http.get(format!("{b}/files/{html}?tenantId=A")).send().await.unwrap();
    assert_eq!(plain.status(), 404);
    // HTML: attachment, octet-stream, nosniff, and sandbox.
    let got = http.get(format!("{b}{url}")).send().await.unwrap();
    assert_eq!(got.status(), 200);
    let h = got.headers();
    assert_eq!(h["content-type"], "application/octet-stream");
    assert!(h["content-disposition"].to_str().unwrap().starts_with("attachment"));
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert!(h["content-security-policy"].to_str().unwrap().contains("sandbox"));
    assert_eq!(got.bytes().await.unwrap().as_ref(), b"<script>alert(1)</script>");
    // An image is shown inline.
    let png = upload_file(&server, &c, "image/png", b"\x89PNG").await;
    let url = vitral::files::signed_url(server.pool(), &png, 60).await.unwrap();
    let got = http.get(format!("{b}{url}")).send().await.unwrap();
    assert_eq!(got.headers()["content-type"], "image/png");
    assert_eq!(got.headers()["content-disposition"], "inline");
    // Valid but expired signature: 404.
    let past = chrono::Utc::now().timestamp() - 10;
    let url = vitral::files::signed_url_at(server.pool(), &png, past).await.unwrap();
    assert_eq!(http.get(format!("{b}{url}")).send().await.unwrap().status(), 404);
    server.shutdown().await;
}

#[tokio::test]
async fn error_mentioning_time_passes_through_as_is_and_cutoff_says_timed_out() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let key = vitral::apikeys::create(server.pool(), "time").await.unwrap();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let b = base(&server.url);
    for (n, text) in ["the appointment time already passed", "execution terminated by hand"].into_iter().enumerate() {
        let r = c
            .subscribe(&format!("t{n}"), "throwsText", json!({"message": text}))
            .await
            .unwrap();
        assert_eq!(r["type"], "error", "{r}");
        assert_eq!(r["message"], text, "{r}");
        let res = http
            .post(format!("{b}/api/query"))
            .bearer_auth(&key.plaintext)
            .header("content-type", "application/json")
            .body(json!({"path": "throwsText", "args": {"message": text}}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 400);
        let body: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
        assert_eq!(body["errorMessage"], text, "{body}");
    }
    // The watchdog does cut it off: that is `timed out`.
    let r = c.subscribe("spin", "spin", json!({})).await.unwrap();
    assert_eq!(r["type"], "error", "{r}");
    assert_eq!(r["message"], "timed out", "{r}");
    server.shutdown().await;
}

#[tokio::test]
async fn scene_throwing_engine_text_is_its_own_error() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let key = vitral::apikeys::create(server.pool(), "texts").await.unwrap();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let b = base(&server.url);
    let api = |args: Value| {
        http.post(format!("{b}/api/query"))
            .bearer_auth(&key.plaintext)
            .header("content-type", "application/json")
            .body(args.to_string())
            .send()
    };
    let texts = [
        "function not registered: throwsText",
        "NOT_LOGGED_IN",
        "server busy",
        "retry read",
        "visible commit without a number",
    ];
    for (n, text) in texts.into_iter().enumerate() {
        let r = c
            .subscribe(&format!("e{n}"), "throwsText", json!({"message": text}))
            .await
            .unwrap();
        assert_eq!((r["type"].as_str(), r["message"].as_str()), (Some("error"), Some(text)), "{r}");
        // The text used to pick the status: 404, 401. It is the scene's error: 400.
        let res = api(json!({"path": "throwsText", "args": {"message": text}})).await.unwrap();
        let status = res.status().as_u16();
        let body: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
        assert_eq!((status, body["errorMessage"].as_str()), (400, Some(text)), "{body}");
    }
    // A route that throws "server busy" failed on its own: 500 without the cause, not 503.
    let res = http
        .get(format!("{b}/http/throw"))
        .query(&[("message", "server busy")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 500);
    assert_eq!(res.text().await.unwrap(), "internal error");
    // The real condition keeps its status.
    let res = api(json!({"path": "doesNotExist", "args": {}})).await.unwrap();
    assert_eq!(res.status().as_u16(), 404);
    let body: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    assert_eq!(body["errorMessage"], "function not registered: doesNotExist", "{body}");
    server.shutdown().await;
}

#[tokio::test]
async fn websocket_does_not_leak_internal_errors() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.mutate("s", "sqlFail", json!({})).await.unwrap();
    assert_eq!(r["type"], "error", "{r}");
    assert_eq!(r["message"], "internal error", "{r}");
    let r = c.mutate("u", "userFail", json!({})).await.unwrap();
    assert!(r["message"].as_str().unwrap().contains("scene message"), "{r}");
    server.shutdown().await;
}

#[tokio::test]
async fn ctx_auth_kind_tells_anonymous_from_key() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let http = reqwest::Client::new();
    let b = base(&server.url);
    let anon: Value = serde_json::from_str(&http.get(format!("{b}/http/kind")).send().await.unwrap().text().await.unwrap()).unwrap();
    assert_eq!(anon, json!({"kind": "anonymous", "user": false}));
    let key = vitral::apikeys::create(server.pool(), "k").await.unwrap();
    let srv = http
        .get(format!("{b}/http/kind"))
        .bearer_auth(&key.plaintext)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let srv: Value = serde_json::from_str(&srv).unwrap();
    assert_eq!(srv, json!({"kind": "server", "user": false}));
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.subscribe("k", "kindQ", json!({})).await.unwrap();
    assert_eq!(r["result"], "server", "{r}");
    server.shutdown().await;
}
