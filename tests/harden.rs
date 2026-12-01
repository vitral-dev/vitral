// Warm-scene hardening: nothing from one call runs in, or is visible to, another.
// A single general isolate in this binary, so every call lands on the same one.
use std::path::PathBuf;

use vitral::harness::{TestServer, WsClient};
use serde_json::{Value, json};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/harden")
}

async fn start() -> TestServer {
    // This binary has only these tests and they all use the same value.
    unsafe {
        std::env::set_var("VITRAL_ISOLATES", "1");
        std::env::set_var("VITRAL_FANOUT_ISOLATES", "1");
    }
    TestServer::start(&dir(), false).await.unwrap()
}

async fn q(c: &WsClient, id: &str, f: &str, tenant: &str) -> Value {
    let r = c.subscribe(id, f, json!({"tenantId": tenant})).await.unwrap();
    assert_eq!(r["type"], "result", "{r}");
    r["result"].clone()
}

async fn m(c: &WsClient, id: &str, f: &str, tenant: &str) -> Value {
    let r = c.mutate(id, f, json!({"tenantId": tenant})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    r["result"].clone()
}

#[tokio::test]
async fn leftover_callback_does_not_write_in_next_call() {
    let server = start().await;
    let c = WsClient::connect(&server.url).await.unwrap();
    m(&c, "m1", "arm", "t1").await;
    let fired = m(&c, "m2", "fire", "t1").await;
    assert_eq!(fired["had"], true, "the second call used the same warm scene: {fired}");
    let tags = q(&c, "q1", "tags", "t1").await;
    assert_eq!(tags, json!(["fire"]), "the old callback wrote into another call's transaction");
    let err = q(&c, "q2", "staleError", "t1").await;
    assert!(err.as_str().is_some_and(|e| e.contains("outside its call")), "{err}");
    server.shutdown().await;
}

#[tokio::test]
async fn deferred_work_apis_are_banned() {
    let server = start().await;
    let c = WsClient::connect(&server.url).await.unwrap();
    let bans = q(&c, "q1", "bans", "t1").await;
    assert_eq!(
        bans,
        json!({"finalization": true, "weakRef": true, "waitAsync": true, "wasmInstantiate": true, "wasmCompile": true})
    );
    server.shutdown().await;
}

#[tokio::test]
async fn things_hung_off_intrinsic_methods_do_not_reach_another_tenant() {
    let server = start().await;
    let c = WsClient::connect(&server.url).await.unwrap();
    q(&c, "q1", "poison", "a").await;
    assert_eq!(q(&c, "q2", "seePoison", "b").await, json!([null, null, null, null, true]));
    server.shutdown().await;
}

#[tokio::test]
async fn regexp_statics_do_not_carry_over_between_calls() {
    let server = start().await;
    let c = WsClient::connect(&server.url).await.unwrap();
    q(&c, "q1", "match", "a").await;
    assert_eq!(
        q(&c, "q2", "lastMatch", "b").await,
        json!([]),
        "no legacy RegExp static keeps the match from another call"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn engine_internals_are_not_visible_from_scene() {
    let server = start().await;
    let c = WsClient::connect(&server.url).await.unwrap();
    let got = q(&c, "q1", "internals", "a").await;
    assert_eq!(got["deno"], "undefined", "{got}");
    assert_eq!(got["denoName"], "undefined", "{got}");
    assert_eq!(got["topArguments"], "undefined", "{got}");
    assert_eq!(got["globalNames"], json!([]), "{got}");
    for name in got["names"].as_array().unwrap() {
        assert_eq!(name, "undefined", "{got}");
    }
    server.shutdown().await;
}
