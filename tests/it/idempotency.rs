#![allow(non_snake_case)]
//! Idempotency keys for client mutations. Against a real Postgres.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use vitral::apikeys;
use vitral::harness::{self, TestServer, WsClient};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/idempotency")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn token(sub: &str) -> String {
    let pem = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/test-key.pem"),
    )
    .unwrap();
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".into());
    let claims = json!({
        "iss": "https://issuer.test",
        "aud": "vitral-test",
        "sub": sub,
        "exp": now() + 3600,
        "iat": now(),
    });
    encode(&header, &claims, &EncodingKey::from_ec_pem(&pem).unwrap()).unwrap()
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

async fn cards(pool: &sqlx::PgPool, tenant: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*)::bigint FROM documents WHERE table_name = 'cards' AND tenant_id = $1",
    )
    .bind(tenant)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn keys(pool: &sqlx::PgPool, key: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*)::bigint FROM mutation_keys WHERE key = $1")
        .bind(key)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn mutate_key(client: &WsClient, id: &str, func: &str, args: Value, key: Option<&str>) -> Value {
    let mut msg = json!({"type": "mutation", "id": id, "fn": func, "args": args});
    if let Some(key) = key {
        msg["idempotencyKey"] = json!(key);
    }
    client.roundtrip(msg, id).await.unwrap()
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap()
}

async fn post(base: &str, bearer: &str, body: Value) -> (u16, Value) {
    let res = http()
        .post(format!("{base}/api/mutation"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn same_key_returns_same_commit_and_single_document() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let issued = apikeys::create(server.pool(), "ack").await.unwrap();
    let anon = WsClient::connect_anonymous(&server.url).await.unwrap();
    let ack = anon.authenticate(Some(&issued.plaintext)).await.unwrap();
    assert_eq!(ack["idempotency"], json!(true), "{ack}");

    let client = WsClient::connect(&server.url).await.unwrap();
    let args = json!({"tenantId": "A", "title": "one"});
    let first = mutate_key(&client, "m1", "addCard", args.clone(), Some("k1")).await;
    let second = mutate_key(&client, "m2", "addCard", args, Some("k1")).await;
    assert_eq!(first["type"], "mutation_ok", "{first}");
    assert!(first.get("replayed").is_none(), "{first}");
    assert_eq!(second["type"], "mutation_ok", "{second}");
    assert_eq!(second["replayed"], json!(true), "{second}");
    assert_eq!(second["logLines"], json!([]), "{second}");
    assert_eq!(second["result"], first["result"]);
    assert_eq!(second["commit"], first["commit"]);
    assert_eq!(cards(server.pool(), "A").await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn without_key_every_call_writes() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let a = mutate_key(&client, "m1", "addCard", json!({"tenantId": "B", "title": "a"}), None).await;
    let b = mutate_key(&client, "m2", "addCard", json!({"tenantId": "B", "title": "b"}), None).await;
    assert_eq!(a["type"], "mutation_ok", "{a}");
    assert_eq!(b["type"], "mutation_ok", "{b}");
    assert!(a.get("replayed").is_none(), "{a}");
    assert_ne!(a["result"], b["result"]);
    assert_eq!(cards(server.pool(), "B").await, 2);
    server.shutdown().await;
}

#[tokio::test]
async fn same_key_with_other_args_does_not_write() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = mutate_key(
        &client,
        "m1",
        "addCard",
        json!({"tenantId": "A", "title": "one"}),
        Some("mix"),
    )
    .await;
    assert_eq!(first["type"], "mutation_ok", "{first}");
    let second = mutate_key(
        &client,
        "m2",
        "addCard",
        json!({"tenantId": "A", "title": "two"}),
        Some("mix"),
    )
    .await;
    assert_eq!(second["type"], "error", "{second}");
    assert_eq!(second["message"], "idempotencyKey already used with a different call");
    assert_eq!(cards(server.pool(), "A").await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn same_key_with_keys_in_other_order_is_replay() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    // `json!` keeps key order (serde_json with `preserve_order`): the text on the wire is
    // different, the call is the same.
    let first = mutate_key(
        &client,
        "m1",
        "addCard",
        json!({"tenantId": "order", "title": "one"}),
        Some("order"),
    )
    .await;
    let second = mutate_key(
        &client,
        "m2",
        "addCard",
        json!({"title": "one", "tenantId": "order"}),
        Some("order"),
    )
    .await;
    assert_eq!(first["type"], "mutation_ok", "{first}");
    assert_eq!(second["type"], "mutation_ok", "{second}");
    assert_eq!(second["replayed"], json!(true), "{second}");
    assert_eq!(second["result"], first["result"]);
    assert_eq!(second["commit"], first["commit"]);
    assert_eq!(cards(server.pool(), "order").await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn key_stored_with_old_hash_is_still_replay() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    // The row left by the previous binary: hash of the text as it arrived, unsorted.
    let args = json!({"title": "old", "tenantId": "legacy"});
    let legacy = vitral::idempotency::legacy_args_hash(&args).expect("the order is not the canonical one");
    sqlx::query(
        "INSERT INTO mutation_keys (tenant, principal, key, fn, args_hash, result, commit_num, at) \
         VALUES ('legacy', 'server:*', 'old', 'addCard', $1, '{\"planted\":true}'::jsonb, 0, now())",
    )
    .bind(&legacy)
    .execute(server.pool())
    .await
    .unwrap();
    let again = mutate_key(&client, "m1", "addCard", args, Some("old")).await;
    assert_eq!(again["type"], "mutation_ok", "{again}");
    assert_eq!(again["replayed"], json!(true), "{again}");
    assert_eq!(again["result"], json!({"planted": true}), "{again}");
    assert_eq!(cards(server.pool(), "legacy").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn failed_call_does_not_store_key() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let args = json!({"tenantId": "gate", "title": "later"});
    let failed = mutate_key(&client, "m1", "gated", args.clone(), Some("gk")).await;
    assert_eq!(failed["type"], "error", "{failed}");
    assert_eq!(failed["message"], "closed");
    assert_eq!(cards(server.pool(), "gate").await, 0);
    assert_eq!(keys(server.pool(), "gk").await, 0);

    harness::seed(server.pool(), "gates", "open", "gate", json!({})).await.unwrap();
    let ok = mutate_key(&client, "m2", "gated", args, Some("gk")).await;
    assert_eq!(ok["type"], "mutation_ok", "{ok}");
    assert!(ok.get("replayed").is_none(), "{ok}");
    assert_eq!(cards(server.pool(), "gate").await, 1);
    assert_eq!(keys(server.pool(), "gk").await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn key_is_per_principal() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let ana = WsClient::connect_anonymous(&server.url).await.unwrap();
    ana.authenticate(Some(&token("ana"))).await.unwrap();
    let beto = WsClient::connect_anonymous(&server.url).await.unwrap();
    beto.authenticate(Some(&token("beto"))).await.unwrap();
    let args = json!({"tenantId": "cross", "title": "users"});
    let a = mutate_key(&ana, "a1", "addCard", args.clone(), Some("shared")).await;
    let b = mutate_key(&beto, "b1", "addCard", args.clone(), Some("shared")).await;
    assert_eq!(a["type"], "mutation_ok", "{a}");
    assert_eq!(b["type"], "mutation_ok", "{b}");
    assert!(a.get("replayed").is_none() && b.get("replayed").is_none(), "{a} {b}");
    assert_ne!(a["result"], b["result"]);
    assert_eq!(cards(server.pool(), "cross").await, 2);

    let server_key = WsClient::connect(&server.url).await.unwrap();
    let user = WsClient::connect_anonymous(&server.url).await.unwrap();
    user.authenticate(Some(&token("ana"))).await.unwrap();
    let sv = json!({"tenantId": "cross", "title": "key"});
    let s = mutate_key(&server_key, "s1", "addCard", sv.clone(), Some("sv")).await;
    let u = mutate_key(&user, "u1", "addCard", sv, Some("sv")).await;
    assert_eq!(s["type"], "mutation_ok", "{s}");
    assert_eq!(u["type"], "mutation_ok", "{u}");
    assert!(s.get("replayed").is_none() && u.get("replayed").is_none(), "{s} {u}");
    assert_eq!(cards(server.pool(), "cross").await, 4);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_concurrent_calls_leave_one_document() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let issued = apikeys::create(server.pool(), "conc").await.unwrap();
    let body = json!({
        "path": "addCard",
        "args": {"tenantId": "conc", "title": "race"},
        "format": "json",
        "idempotencyKey": "race"
    });
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let base = base.clone();
        let bearer = issued.plaintext.clone();
        let body = body.clone();
        tasks.push(tokio::spawn(async move { post(&base, &bearer, body).await }));
    }
    let done = join_all(tasks).await;
    let mut fresh = 0;
    let mut replayed = 0;
    let mut commits = Vec::new();
    let mut values = Vec::new();
    for item in done {
        let (status, body) = item.unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "success", "{body}");
        if body.get("replayed") == Some(&json!(true)) {
            replayed += 1;
            assert_eq!(body["logLines"], json!([]), "{body}");
        } else {
            fresh += 1;
            assert!(body.get("replayed").is_none(), "{body}");
        }
        commits.push(body["commit"].clone());
        values.push(body["value"].clone());
    }
    assert_eq!(fresh, 1, "applied={fresh} replayed={replayed}");
    assert_eq!(replayed, 19);
    assert!(commits.iter().all(|c| c == &commits[0]), "{commits:?}");
    assert!(values.iter().all(|v| v == &values[0]), "{values:?}");
    assert_eq!(cards(server.pool(), "conc").await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn expired_key_can_be_reused_and_sweep_deletes_it() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let args = json!({"tenantId": "ttl", "title": "old"});
    let first = mutate_key(&client, "m1", "addCard", args.clone(), Some("old")).await;
    assert_eq!(first["type"], "mutation_ok", "{first}");
    sqlx::query("UPDATE mutation_keys SET at = now() - interval '25 hours' WHERE key = 'old'")
        .execute(server.pool())
        .await
        .unwrap();
    let second = mutate_key(&client, "m2", "addCard", args, Some("old")).await;
    assert_eq!(second["type"], "mutation_ok", "{second}");
    assert!(second.get("replayed").is_none(), "{second}");
    assert_ne!(second["result"], first["result"]);
    assert_eq!(cards(server.pool(), "ttl").await, 2);
    assert_eq!(keys(server.pool(), "old").await, 1);

    sqlx::query("UPDATE mutation_keys SET at = now() - interval '25 hours' WHERE key = 'old'")
        .execute(server.pool())
        .await
        .unwrap();
    let deleted = vitral::idempotency::expire(server.pool()).await.unwrap();
    assert!(deleted >= 1, "deleted={deleted}");
    assert_eq!(keys(server.pool(), "old").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_key_is_400() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let issued = apikeys::create(server.pool(), "bad").await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let long = "a".repeat(129);
    let bads = [
        json!(long),
        json!("a b"),
        json!(1),
    ];
    for (n, bad) in bads.into_iter().enumerate() {
        let mut http_body = json!({
            "path": "addCard",
            "args": {"tenantId": "bad", "title": "x"},
            "format": "json"
        });
        http_body["idempotencyKey"] = bad.clone();
        let (status, body) = post(&base, &issued.plaintext, http_body).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["errorMessage"], "invalid idempotencyKey", "{body}");

        let id = format!("w{n}");
        let mut msg = json!({
            "type": "mutation",
            "id": id,
            "fn": "addCard",
            "args": {"tenantId": "bad", "title": "x"}
        });
        msg["idempotencyKey"] = bad;
        let reply = client.roundtrip(msg, &id).await.unwrap();
        assert_eq!(reply["type"], "error", "{reply}");
        assert_eq!(reply["message"], "invalid idempotencyKey", "{reply}");
    }
    assert_eq!(cards(server.pool(), "bad").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn mutation_without_changes_repeats_its_commit() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let args = json!({"tenantId": "noop", "n": 7});
    let first = mutate_key(&client, "m1", "ping", args.clone(), Some("p")).await;
    let second = mutate_key(&client, "m2", "ping", args, Some("p")).await;
    assert_eq!(first["type"], "mutation_ok", "{first}");
    assert_eq!(second["replayed"], json!(true), "{second}");
    assert_eq!(second["commit"], first["commit"]);
    assert_eq!(second["result"], first["result"]);
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT commit_num, commit_id FROM mutation_keys WHERE key = 'p'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(row.0, first["commit"].as_i64());
    assert_eq!(row.1, None);
    server.shutdown().await;
}

#[tokio::test]
async fn replay_without_commit_num_or_commit_row_does_not_hang() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = mutate_key(
        &client,
        "m1",
        "addCard",
        json!({"tenantId": "gap", "title": "g1"}),
        Some("gap"),
    )
    .await;
    assert_eq!(first["type"], "mutation_ok", "{first}");
    let c1 = first["commit"].as_i64().unwrap();
    let later = mutate_key(
        &client,
        "m2",
        "addCard",
        json!({"tenantId": "gap", "title": "g2"}),
        None,
    )
    .await;
    assert!(later["commit"].as_i64().unwrap() > c1, "{later}");
    sqlx::query("UPDATE mutation_keys SET commit_num = NULL WHERE key = 'gap'")
        .execute(server.pool())
        .await
        .unwrap();
    let deleted = sqlx::query(
        "DELETE FROM commits WHERE id = (SELECT commit_id FROM mutation_keys WHERE key = 'gap')",
    )
    .execute(server.pool())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(deleted, 1);
    let replay = mutate_key(
        &client,
        "m3",
        "addCard",
        json!({"tenantId": "gap", "title": "g1"}),
        Some("gap"),
    )
    .await;
    assert_eq!(replay["replayed"], json!(true), "{replay}");
    assert_eq!(replay["result"], first["result"]);
    assert!(replay["commit"].as_i64().unwrap() >= c1, "{replay}");
    assert_eq!(cards(server.pool(), "gap").await, 2);
    server.shutdown().await;
}

#[tokio::test]
async fn replay_does_not_spend_mutation_token() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let issued = apikeys::create(server.pool(), "slow").await.unwrap();
    let key = &issued.plaintext;
    let first_body = json!({
        "path": "addCard",
        "args": {"tenantId": "slow", "title": "one"},
        "format": "json",
        "idempotencyKey": "first"
    });
    let (status, body) = post(&base, key, first_body.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("replayed").is_none(), "{body}");
    let (status, again) = post(&base, key, first_body).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["replayed"], json!(true), "{again}");
    assert_eq!(again["commit"], body["commit"]);
    let (status, limited) = post(
        &base,
        key,
        json!({
            "path": "addCard",
            "args": {"tenantId": "slow", "title": "two"},
            "format": "json",
            "idempotencyKey": "second"
        }),
    )
    .await;
    assert_eq!(status, 429, "{limited}");
    assert_eq!(limited["errorData"]["limit"], "mutations", "{limited}");
    assert_eq!(cards(server.pool(), "slow").await, 1);
    assert_eq!(keys(server.pool(), "second").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn replay_through_gate_spends_query_token() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let key = apikeys::create(server.pool(), "qproj").await.unwrap().plaintext;
    let call = |n: i64| {
        json!({"path": "projectPing", "args": {"tenantId": "qslow", "n": n}, "format": "json", "idempotencyKey": "q1"})
    };
    let (status, first) = post(&base, &key, call(1)).await;
    assert_eq!(status, 200, "{first}");
    // The first replay goes through the gate: it spends the only query token (the mutation one doesn't count).
    let (status, again) = post(&base, &key, call(1)).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["replayed"], json!(true), "{again}");
    // The second no longer has it: the limit it names is the query one.
    let (status, limited) = post(&base, &key, call(1)).await;
    assert_eq!(status, 429, "{limited}");
    assert_eq!(limited["errorData"]["limit"], "queries", "{limited}");
    assert_eq!(keys(server.pool(), "q1").await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn sweep_deletes_more_rows_than_old_cap() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    // 50 batches of 1000 used to be the cap for one pass. A single call must handle more.
    const N: i64 = 50 * 1000 + 1;
    sqlx::query(
        "INSERT INTO mutation_keys (tenant, principal, key, fn, args_hash, result, at) \
         SELECT 'sweep', 'p', 'k' || g, 'addCard', 'h', '{}'::jsonb, now() - interval '25 hours' \
         FROM generate_series(1, $1) AS g",
    )
    .bind(N)
    .execute(server.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO mutation_keys (tenant, principal, key, fn, args_hash, result, at) \
         VALUES ('sweep', 'p', 'live', 'addCard', 'h', '{}'::jsonb, now())",
    )
    .execute(server.pool())
    .await
    .unwrap();
    let deleted = vitral::idempotency::expire(server.pool()).await.unwrap();
    assert_eq!(deleted, N as u64, "deleted={deleted}");
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM mutation_keys WHERE tenant = 'sweep' AND key <> 'live'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(left, 0);
    assert_eq!(keys(server.pool(), "live").await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn retry_near_ttl_is_not_internal_error() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let pending = tokio::spawn(async move {
        mutate_key(
            &client,
            "m1",
            "holdCard",
            json!({"tenantId": "edge", "title": "edge"}),
            Some("edge"),
        )
        .await
    });
    // The mutation leaves its transaction open. The key lands 30 ms after the cutoff
    // of THAT now(): the WHERE doesn't overwrite it and the later lookup no longer sees it.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut planted = 0u64;
    while Instant::now() < deadline {
        planted = sqlx::query(
            "INSERT INTO mutation_keys (tenant, principal, key, fn, args_hash, result, at) \
             SELECT 'edge', 'server:*', 'edge', 'holdCard', 'h', '{\"planted\":true}'::jsonb, \
                    xact_start - interval '24 hours' + interval '30 milliseconds' \
             FROM ( \
               SELECT a.xact_start \
               FROM pg_stat_activity a \
               JOIN pg_locks l ON l.pid = a.pid \
               JOIN pg_class c ON c.oid = l.relation \
               JOIN pg_namespace n ON n.oid = c.relnamespace \
               WHERE n.nspname = current_schema() \
                 AND c.relname = 'documents' \
                 AND a.xact_start IS NOT NULL \
                 AND a.pid <> pg_backend_pid() \
               ORDER BY a.xact_start \
               LIMIT 1 \
             ) AS open_tx",
        )
        .execute(server.pool())
        .await
        .unwrap()
        .rows_affected();
        if planted == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(planted, 1, "the mutation's transaction was never seen");
    tokio::time::sleep(Duration::from_millis(100)).await;
    harness::seed(server.pool(), "gates", "go", "edge", json!({})).await.unwrap();
    let reply = pending.await.unwrap();
    assert_eq!(reply["type"], "mutation_ok", "{reply}");
    assert!(reply.get("replayed").is_none(), "{reply}");
    assert!(reply["result"]["id"].is_string(), "{reply}");
    assert_eq!(cards(server.pool(), "edge").await, 1);
    assert_eq!(keys(server.pool(), "edge").await, 1);
    server.shutdown().await;
}
