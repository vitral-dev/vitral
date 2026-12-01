#![allow(non_snake_case)]
use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{json, Value};

fn stock_of(result: &Value, id: &str) -> Option<i64> {
    result.as_array().unwrap_or(&Vec::new()).iter().find_map(|doc| {
        if doc.get("id").and_then(Value::as_str) == Some(id) {
            Some(harness::as_i64(&doc["stock"]))
        } else {
            None
        }
    })
}

#[tokio::test]
async fn catalogo_of_A_mueve_cuando_cambia_stock_of_A() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    harness::seed(
        server.pool(),
        "products",
        "p1",
        "A",
        json!({"stock": 5}),
    )
    .await
    .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = client
        .subscribe("c1", "listProducts", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(stock_of(&first["result"], "p1"), Some(5));
    let before = harness::as_i64(&first["commit"]);
    let adjusted = client
        .mutate(
            "m1",
            "adjustStock",
            json!({"tenantId": "A", "productId": "p1", "delta": 2}),
        )
        .await
        .unwrap();
    assert_eq!(adjusted["type"], "mutation_ok", "{adjusted}");
    let next = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "c1"
                    && harness::as_i64(&msg["commit"]) > before
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(stock_of(&next["result"], "p1"), Some(7));
    server.shutdown().await;
}

#[tokio::test]
async fn ajuste_of_stock_of_B_not_despierta_catalogo_of_A() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    harness::seed(server.pool(), "products", "pa", "A", json!({"stock": 1}))
        .await
        .unwrap();
    harness::seed(server.pool(), "products", "pb", "B", json!({"stock": 3}))
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let list_a = client
        .subscribe("a", "listProducts", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(stock_of(&list_a["result"], "pa"), Some(1));
    let adjusted = client
        .mutate(
            "m1",
            "adjustStock",
            json!({"tenantId": "B", "productId": "pb", "delta": 1}),
        )
        .await
        .unwrap();
    assert_eq!(adjusted["type"], "mutation_ok", "{adjusted}");
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("a").len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn detalle_of_other_producto_not_despierta() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    harness::seed(server.pool(), "products", "p1", "A", json!({"stock": 4}))
        .await
        .unwrap();
    harness::seed(server.pool(), "products", "p2", "A", json!({"stock": 8}))
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let detail = client
        .subscribe(
            "detalle",
            "getProduct",
            json!({"tenantId": "A", "id": "p1"}),
        )
        .await
        .unwrap();
    assert_eq!(harness::as_i64(&detail["result"]["stock"]), 4);
    let list = client
        .subscribe("lista", "listProducts", json!({"tenantId": "A"}))
        .await
        .unwrap();
    let before = harness::as_i64(&list["commit"]);
    let adjusted = client
        .mutate(
            "m1",
            "adjustStock",
            json!({"tenantId": "A", "productId": "p2", "delta": 1}),
        )
        .await
        .unwrap();
    assert_eq!(adjusted["type"], "mutation_ok", "{adjusted}");
    let woken = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "lista"
                    && harness::as_i64(&msg["commit"]) > before
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(stock_of(&woken["result"], "p2"), Some(9));
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("detalle").len(), 1);
    server.shutdown().await;
}

#[test]
fn scene_not_ve_postgres() {
    let banned = [
        "SQL",
        "DATABASE_URL",
        "sqlx",
        "pgvector",
        "tsvector",
        "to_tsvector",
        "FILE_ROOT",
        "postgres",
        "Postgres",
        "POSTGRES",
    ];
    let dir = harness::scenes_dir();
    let mut files = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".ts"))
        })
        .collect::<Vec<_>>();
    files.sort();
    assert!(!files.is_empty());
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        for token in banned {
            assert!(
                !text.contains(token),
                "{} contiene {token}",
                path.display()
            );
        }
    }
}
