#![allow(non_snake_case)]
// The reference scenes call `ctx.auth.requireMember(args.tenantId)` in every public query and
// mutation: the `tenantId` in the arguments is not access control. A key scoped to tenant A
// cannot read or write anything of B's in any of them.
use vitral::harness::{self, TestServer, WsClient};
use serde_json::{json, Value};

fn denied(reply: &Value) -> bool {
    reply["type"] == "error" && reply.to_string().contains("no access")
}

#[tokio::test]
async fn a_key_for_A_touches_nothing_of_B_in_reference_scenes() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let all = WsClient::connect(&server.url).await.unwrap();
    let task = all
        .mutate("t", "addTask", json!({"tenantId": "B", "title": "from B"}))
        .await
        .unwrap();
    assert_eq!(task["type"], "mutation_ok", "{task}");
    let task_id = task["result"]["id"].as_str().unwrap().to_string();
    let before: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM documents")
        .fetch_one(server.pool())
        .await
        .unwrap();

    let scoped = vitral::apikeys::create_scoped(server.pool(), "only-a", Some("A"))
        .await
        .unwrap();
    let a = WsClient::connect_anonymous(&server.url).await.unwrap();
    a.authenticate(Some(&scoped.plaintext)).await.unwrap();

    // In its own tenant, A's key gets through.
    let own = a.subscribe("own", "listTasks", json!({"tenantId": "A"})).await.unwrap();
    assert_eq!(own["type"], "result", "{own}");

    let queries = [
        ("listTasks", json!({"tenantId": "B"})),
        ("getTask", json!({"tenantId": "B", "id": task_id})),
        ("listProducts", json!({"tenantId": "B"})),
        ("getProduct", json!({"tenantId": "B", "id": "p1"})),
        ("listPings", json!({"tenantId": "B"})),
        ("listAttachments", json!({"tenantId": "B"})),
        ("searchTasks", json!({"tenantId": "B", "text": "from"})),
        ("nearestNotes", json!({"tenantId": "B", "vector": [0.0, 0.0, 1.0]})),
    ];
    for (i, (name, args)) in queries.into_iter().enumerate() {
        let reply = a.subscribe(&format!("q{i}"), name, args).await.unwrap();
        assert!(denied(&reply), "{name}: {reply}");
    }

    let mutations = [
        ("addTask", json!({"tenantId": "B", "title": "intruder"})),
        (
            "scheduleReminder",
            json!({"tenantId": "B", "title": "intruder", "runAt": 0, "fail": false}),
        ),
        ("adjustStock", json!({"tenantId": "B", "productId": "p1", "delta": 1})),
        (
            "requestPing",
            json!({"tenantId": "B", "url": "http://127.0.0.1:9/", "fail": false, "failFirstAttempt": false}),
        ),
        (
            "reserveAttachment",
            json!({"tenantId": "B", "name": "x.txt", "contentType": "text/plain"}),
        ),
        (
            "addNote",
            json!({"tenantId": "B", "text": "intruder", "embedding": [1.0, 0.0, 0.0]}),
        ),
    ];
    for (i, (name, args)) in mutations.into_iter().enumerate() {
        let reply = a.mutate(&format!("m{i}"), name, args).await.unwrap();
        assert!(denied(&reply), "{name}: {reply}");
    }

    let after: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM documents")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(after, before, "a rejected mutation leaves no documents");
    let jobs: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM jobs")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(jobs, 0, "a rejected mutation schedules no jobs");
    server.shutdown().await;
}
