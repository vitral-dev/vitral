use std::path::PathBuf;

use vitral::harness::{TestServer, WsClient};
use serde_json::{Value, json};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/warm")
}

async fn notes(c: &WsClient, id: &str, tenant: &str) -> Vec<Value> {
    let r = c
        .subscribe(id, "notes", json!({"tenantId": tenant}))
        .await
        .unwrap();
    r["result"].as_array().cloned().unwrap_or_default()
}

#[tokio::test]
async fn now_and_newid_keep_working_without_savepoint() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c
        .mutate("m1", "add", json!({"tenantId": "t1"}))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    assert!(r["result"]["id"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(r["result"]["at"].as_f64().is_some_and(|at| at > 0.0));
    assert_eq!(notes(&c, "q1", "t1").await.len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn failed_write_rolls_back_even_if_handler_catches() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c
        .mutate("m1", "caught", json!({"tenantId": "t1"}))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    assert_eq!(r["result"]["failed"], true);
    let docs = notes(&c, "q1", "t1").await;
    assert_eq!(docs.len(), 1, "{docs:?}");
    assert_eq!(docs[0]["id"], r["result"]["ok"]);
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'notes'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(stored, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn declare_inside_call_does_not_change_registry() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.mutate("m1", "declareInside", json!({})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    let r = c.mutate("m2", "ghost", json!({})).await.unwrap();
    assert_eq!(r["type"], "error", "{r}");
    // Later calls see the full registry from load time.
    let r = c
        .mutate("m3", "add", json!({"tenantId": "t2"}))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    server.shutdown().await;
}

async fn query(c: &WsClient, id: &str, func: &str) -> Value {
    let r = c.subscribe(id, func, json!({})).await.unwrap();
    assert_eq!(r["type"], "result", "{r}");
    r["result"].clone()
}

#[tokio::test]
async fn warm_scene_does_not_leak_state_between_calls() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.mutate("h", "hijack", json!({})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    for i in 0..5 {
        assert_eq!(query(&c, &format!("n{i}"), "plain").await, json!("normal"));
    }
    let r = c.mutate("d", "dirty", json!({})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    for i in 0..5 {
        let r = query(&c, &format!("c{i}"), "clean").await;
        assert_eq!(
            r,
            json!({"leak": null, "protoLeak": null, "hidden": null, "symbol": null, "dateBanned": true, "randomBanned": true})
        );
    }
    // Back-to-back calls take the first free slot (the same isolate): the warm scene is reused.
    let counters = vitral::metrics::snapshot(json!({}))["counters"].clone();
    assert!(counters["warm_hit"].as_u64().unwrap_or(0) > 0, "{counters}");
    assert!(counters["warm_dropped"].as_u64().unwrap_or(0) > 0, "dirty discards the scene: {counters}");
    server.shutdown().await;
}

#[tokio::test]
async fn scene_polyfill_keeps_working() {
    // The scene touches Array.prototype when evaluated: reset undoes it, the warm scene is discarded,
    // and the next call evaluates it again (no warm scene, but correct).
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/warm_polyfill");
    let server = TestServer::start(&dir, false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for i in 0..5 {
        assert_eq!(query(&c, &format!("p{i}"), "polyfill").await, json!(3));
    }
    server.shutdown().await;
}

#[tokio::test]
async fn tenant_scene_state_is_not_seen_by_another_tenant() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let call = |id: &'static str, tenant: &'static str, value: &'static str| {
        let c = &c;
        async move {
            let r = c.subscribe(id, "remember", json!({"tenantId": tenant, "value": value})).await.unwrap();
            assert_eq!(r["type"], "result", "{r}");
            r["result"].clone()
        }
    };
    // Back-to-back calls use the same isolate (the first free slot).
    assert_eq!(call("a1", "ta", "a1").await, json!(["a1"]));
    assert_eq!(call("a2", "ta", "a2").await, json!(["a1", "a2"]), "the same tenant reuses its warm scene");
    assert_eq!(call("b1", "tb", "b1").await, json!(["b1"]), "tenant B does not see what A left behind");
    assert_eq!(call("a3", "ta", "a3").await, json!(["a1", "a2", "a3"]));
    assert_eq!(call("b2", "tb", "b2").await, json!(["b1", "b2"]));
    server.shutdown().await;
}
