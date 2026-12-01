//! `defineTable` validates every write; `returns` validates the result; codegen.

use std::path::PathBuf;

use vitral::access::Mode;
use vitral::harness::{TestServer, WsClient};
use serde_json::{Value, json};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema")
}

async fn m(c: &WsClient, id: &str, f: &str, args: Value) -> Value {
    c.mutate(id, f, args).await.unwrap()
}

fn good() -> Value {
    json!({"name": "Ana", "status": "lead", "score": 3, "tags": {"vip": true}})
}

#[tokio::test]
async fn writes_validated_against_schema() {
    let server = TestServer::start_with(&dir(), false, Mode::Warn).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();

    let ok = m(&c, "a", "addContact", json!({"doc": good()})).await;
    assert_eq!(ok["type"], "mutation_ok", "{ok}");
    let id = ok["result"]["id"].as_str().unwrap().to_string();

    let cases = [
        json!({"name": "B", "status": "vip", "score": 1, "tags": {}}),
        json!({"name": "B", "status": "lead", "score": 1.5, "tags": {}}),
        json!({"name": "B", "status": "lead", "score": 1, "tags": {"x": "no"}}),
        json!({"status": "lead", "score": 1, "tags": {}}),
        json!({"name": "B", "status": "lead", "score": 1, "tags": {}, "extra": 1}),
        json!({"name": "B", "status": "lead", "score": 1, "tags": {}, "owner": ""}),
    ];
    for (i, doc) in cases.iter().enumerate() {
        let r = m(&c, &format!("bad{i}"), "addContact", json!({"doc": doc})).await;
        assert_eq!(r["type"], "error", "case {i}: {r}");
    }
    let r = m(&c, "n", "addContact", json!({"doc": {"name": "C", "status": "customer", "score": 0, "tags": {}, "note": null, "owner": "u1"}})).await;
    assert_eq!(r["type"], "mutation_ok", "{r}");

    let p = m(&c, "p1", "patchContact", json!({"id": id, "fields": {"status": "nope"}})).await;
    assert_eq!(p["type"], "error", "{p}");
    let p = m(&c, "p2", "patchContact", json!({"id": id, "fields": {"status": "customer"}})).await;
    assert_eq!(p["type"], "mutation_ok", "{p}");

    // strict: false allows extra fields but still validates the declared ones.
    assert_eq!(m(&c, "l1", "addLog", json!({"doc": {"msg": "hello", "x": 1}})).await["type"], "mutation_ok");
    assert_eq!(m(&c, "l2", "addLog", json!({"doc": {"msg": 1}})).await["type"], "error");

    // Invalid returns: the mutation fails and writes nothing.
    let r = m(&c, "br", "badReturn", json!({})).await;
    assert_eq!(r["type"], "error", "{r}");
    let count = c.subscribe("c", "count", json!({})).await.unwrap();
    assert_eq!(count["result"], json!({"contacts": 2, "logs": 1}), "{count}");
    server.shutdown().await;
}

#[tokio::test]
async fn codegen_types_for_tables_and_functions() {
    let server = TestServer::start_with(&dir(), false, Mode::Warn).await.unwrap();
    let reg = server.engine.registry_snapshot();
    let model = vitral::codegen::data_model(&reg);
    let api = vitral::codegen::api(&reg);
    assert!(model.contains("export type Doc_contacts = { id: Id<\"contacts\">; tenantId: string; name: string; note?: (string) | (null) | null; owner?: Id<\"users\"> | null; score: number; status: (\"lead\") | (\"customer\"); tags: Record<string, boolean>; }"), "{model}");
    assert!(model.contains("export type Doc_logs = { id: Id<\"logs\">; tenantId: string; msg: string; } & Record<string, unknown>"), "{model}");
    assert!(model.contains("  contacts: Doc_contacts;"), "{model}");
    assert!(api.contains("\"addContact\": FunctionRef<\"mutation\", { doc: any; }, { id: Id<\"contacts\">; }>;"), "{api}");
    assert!(api.contains("\"count\": FunctionRef<\"query\", { }, { contacts: number; logs: number; }>;"), "{api}");
    // No `access` in the test scene; the comment says so.
    assert!(api.contains("  /** access: undeclared */\n  \"count\":"), "{api}");
    assert!(!api.contains("hidden"), "{api}");
    server.shutdown().await;
}
