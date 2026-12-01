#![allow(non_snake_case)]
//! Declared indexes, ranges, OR/NOT, cursor pagination and per-range reactivity.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use vitral::harness::{self, TestServer, WsClient};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/indexes")
}

async fn q(c: &WsClient, id: &str, f: &str, args: Value) -> Value {
    let r = c.subscribe(id, f, args).await.unwrap();
    assert_eq!(r["type"], "result", "{r}");
    c.send(&json!({"type": "unsubscribe", "id": id})).await.unwrap();
    r["result"].clone()
}

async fn send(c: &WsClient, id: &str, channel: &str, time: i64, kind: &str) -> String {
    let r = c
        .mutate(id, "send", json!({"channel": channel, "time": time, "kind": kind, "author": "a@x"}))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    r["result"]["id"].as_str().unwrap().to_string()
}

fn times(v: &Value) -> Vec<i64> {
    v.as_array().unwrap().iter().map(|d| d["time"].as_i64().unwrap()).collect()
}

#[tokio::test]
async fn ranges_order_and_filters() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for (i, t) in [30, 10, 50, 20, 40, 60, -5].iter().enumerate() {
        let kind = if t % 20 == 0 { "b" } else { "a" };
        send(&c, &format!("m{i}"), "general", *t, kind).await;
    }
    send(&c, "mx", "other", 25, "a").await;
    assert_eq!(times(&q(&c, "q1", "range", json!({"channel": "general", "from": 10, "to": 40})).await), vec![10, 20, 30]);
    assert_eq!(times(&q(&c, "q2", "latest", json!({"channel": "general", "n": 3})).await), vec![60, 50, 40]);
    // kind a: 30,10,50,-5 ; kind b with time >= 50: 60  (20 and 40 are b but < 50)
    assert_eq!(times(&q(&c, "q3", "kinds", json!({"channel": "general"})).await), vec![-5, 10, 30, 50, 60]);
    let bad = c.subscribe("q4", "badIndex", json!({})).await.unwrap();
    assert_eq!(bad["type"], "error");
    server.shutdown().await;
}

#[tokio::test]
async fn pagination_without_duplicates_or_gaps_with_inserts_in_between() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for t in 0..25 {
        send(&c, &format!("m{t}"), "p", t * 2, "a").await;
    }
    for desc in [false, true] {
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let mut args = json!({"channel": "p", "numItems": 7, "desc": desc});
            if let Some(c) = &cursor {
                args["cursor"] = json!(c);
            }
            let page = q(&c, &format!("pg{desc}{pages}"), "page", args).await;
            seen.extend(times(&page["page"]));
            cursor = Some(page["continueCursor"].as_str().unwrap().to_string());
            pages += 1;
            if pages == 2 && !desc {
                // An insert behind the cursor doesn't show up; one ahead of it does.
                send(&c, "early", "p", 1, "a").await;
                send(&c, "late", "p", 1001, "a").await;
            }
            if page["isDone"].as_bool().unwrap() {
                break;
            }
            assert!(pages < 20);
        }
        let mut sorted = seen.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), seen.len(), "duplicates: {seen:?}");
        if !desc {
            assert!(seen.contains(&1001) && !seen.contains(&1), "{seen:?}");
            assert_eq!(seen.len(), 26);
        } else {
            assert_eq!(seen.len(), 27);
            assert!(seen.windows(2).all(|w| w[0] > w[1]));
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn join_by_index() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    c.mutate("u", "addUser", json!({"email": "a@x", "name": "Ana"})).await.unwrap();
    send(&c, "m", "j", 1, "a").await;
    let out = q(&c, "q", "withAuthors", json!({"channel": "j"})).await;
    assert_eq!(out, json!([{"time": 1, "author": "Ana"}]));
    server.shutdown().await;
}

#[tokio::test]
async fn range_subscription_only_wakes_on_writes_in_its_range() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let first = c.subscribe("live", "range", json!({"channel": "g", "from": 10, "to": 20})).await.unwrap();
    assert_eq!(first["result"], json!([]));
    let before = server.fanout_count("range");
    send(&c, "out1", "g", 25, "a").await; // outside the range
    send(&c, "out2", "h", 15, "a").await; // another channel
    harness::wait_fanout(&server.engine).await;
    assert_eq!(
        server.fanout_count("range"),
        before,
        "a neighbouring write woke the query"
    );
    let id = send(&c, "in", "g", 15, "a").await;
    c.wait_result(
        "live",
        |r| times(&r["result"]) == vec![15],
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|_| panic!("{:?}", c.results("live")));
    // Moving the document out of the range also wakes it.
    c.mutate("mv", "move", json!({"id": id, "channel": "h"}))
        .await
        .unwrap();
    c.wait_result(
        "live",
        |r| r["result"] == json!([]),
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|_| panic!("{:?}", c.results("live")));
    server.shutdown().await;
}
