//! `POST /admin/external-write`: telling the engine about rows that were changed without the
//! capture seeing it (a write made with the triggers disabled), so subscribers re-run and the
//! derived entries are rebuilt. The admin token is a process variable, so this file is its own
//! binary. Each test starts its own engine in its own schema with an explicit configuration.
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use vitral::extwrites::Config;
use vitral::harness::{self, TestServer, WsClient};

mod common;

const ADMIN: &str = "hint-test-admin-token-0123456789";
const WAIT: Duration = Duration::from_secs(20);

fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
    });
}

fn dir() -> std::path::PathBuf {
    harness::fixtures_dir().join("external")
}

async fn start_with(mut cfg: Config) -> TestServer {
    init();
    // The limit on how often table-wide commits take the scope lock has its own tests.
    cfg.wide_lock_min_ms = 0;
    TestServer::start_ext(&dir(), cfg).await.unwrap()
}

async fn start(spec: &str) -> TestServer {
    start_with(Config::parse(spec).unwrap()).await
}

/// A session as psql would open it: same schema, no engine marker in `application_name`.
async fn raw(server: &TestServer) -> PgConnection {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .application_name("psql");
    PgConnection::connect_with(&opts).await.unwrap()
}

async fn run(conn: &mut PgConnection, sql: &str) {
    sqlx::raw_sql(sql)
        .execute(conn)
        .await
        .unwrap_or_else(|err| panic!("{err} in: {sql}"));
}

/// A writer whose triggers are off: nothing it does is recorded.
async fn raw_without_triggers(server: &TestServer) -> PgConnection {
    let mut psql = raw(server).await;
    run(&mut psql, "ALTER TABLE documents DISABLE TRIGGER USER").await;
    psql
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// `POST /admin/external-write`; returns the status and the JSON body (null if it has none).
async fn post_with(server: &TestServer, token: Option<&str>, body: &str) -> (u16, Value) {
    let base = server.url.replacen("ws://", "http://", 1);
    let mut req = reqwest::Client::new()
        .post(format!("{}/admin/external-write", base.trim_end_matches('/')))
        .body(body.to_string());
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn hint(server: &TestServer, body: Value) -> Value {
    let (status, out) = post_with(server, Some(ADMIN), &body.to_string()).await;
    assert_eq!(status, 200, "{out}");
    out
}

/// Commits written by hints (any origin of this feature), whatever their number.
async fn hint_commits(pool: &PgPool) -> i64 {
    count(
        pool,
        "SELECT count(*) FROM commits WHERE origin IN ('ext-hint', 'ext-notify')",
    )
    .await
}

fn doc_sql(table: &str, id: &str, tenant: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('{table}', '{id}', '{tenant}', \
          '{{\"id\":\"{id}\",\"tenantId\":\"{tenant}\",\"n\":1,\"status\":\"open\"}}', 1)"
    )
}

fn order_sql(id: &str, tenant: &str) -> String {
    doc_sql("orders", id, tenant)
}

fn item_sql(id: &str, tenant: &str, kind: &str, title: &str) -> String {
    let doc = json!({"id": id, "tenantId": tenant, "kind": kind, "title": title})
        .to_string()
        .replace('\'', "''");
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('items', '{id}', '{tenant}', '{doc}', 1)"
    )
}

fn ids(msg: &Value) -> Vec<String> {
    let mut out: Vec<String> = msg["result"]
        .as_array()
        .map(|rows| rows.iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    out.sort();
    out
}

async fn wait_ids(c: &WsClient, id: &str, want: &[&str]) {
    let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
    c.wait_result(id, |m| ids(m) == want, WAIT)
        .await
        .unwrap_or_else(|err| panic!("{id} never showed {want:?}: {err}"));
}

async fn sub(c: &WsClient, id: &str, func: &str, args: Value) -> Value {
    let first = c.subscribe(id, func, args).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    first
}

async fn sub_list(c: &WsClient, id: &str, table: &str, tenant: &str) -> Value {
    sub(c, id, "list", json!({"table": table, "tenantId": tenant})).await
}

async fn sub_get(c: &WsClient, id: &str, table: &str, doc: &str, tenant: &str) -> Value {
    sub(c, id, "get", json!({"table": table, "id": doc, "tenantId": tenant})).await
}

/// Waits until every commit is numbered and the reconciler has handled every `ext` and
/// `ext-hint` commit, then until the fan-out is done: a count of re-runs taken afterwards does not
/// move because of a late reconcile commit.
async fn quiesce(server: &TestServer, c: &WsClient) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let caught_up = count(
            server.pool(),
            "SELECT count(*) FROM ext_reconcile_state WHERE cursor = (SELECT coalesce(max(num), 0) \
             FROM commits WHERE origin IN ('ext', 'ext-hint'))",
        )
        .await;
        let unnumbered =
            count(server.pool(), "SELECT count(*) FROM commits WHERE num IS NULL").await;
        if caught_up == 1 && unnumbered == 0 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the reconciler never caught up");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    harness::settle_fanout(&server.engine, c).await;
}

/// Announces a change to a table and tenant nobody reads, and waits until the engine has numbered,
/// reconciled and delivered it. Numbers follow the order of the commits, and the reconciler and
/// the fan-out follow the numbers: whatever an earlier write had recorded has been through both.
async fn fence(server: &TestServer, c: &WsClient) {
    let out = hint(server, json!({"table": "fence", "tenantId": "fence"})).await;
    let passed = format!(
        "SELECT count(*) FROM ext_reconcile_state \
         WHERE cursor >= (SELECT num FROM commits WHERE id = {})",
        out["commit"].as_i64().unwrap()
    );
    common::wait_until("the reconciler passed the fence", || async {
        count(server.pool(), &passed).await == 1
    })
    .await;
    harness::settle_fanout(&server.engine, c).await;
}

#[tokio::test]
async fn the_admin_token_is_required() {
    let server = start("orders").await;
    let body = json!({"table": "orders"}).to_string();
    let (none, _) = post_with(&server, None, &body).await;
    assert_eq!(none, 401);
    let (wrong, _) = post_with(&server, Some(&"x".repeat(ADMIN.len())), &body).await;
    assert_eq!(wrong, 401);
    assert_eq!(hint_commits(server.pool()).await, 0, "nothing was written");
    let (ok, out) = post_with(&server, Some(ADMIN), &body).await;
    assert_eq!(ok, 200, "{out}");
    assert_eq!(hint_commits(server.pool()).await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn it_is_refused_when_writes_made_in_postgres_are_off() {
    let server = start_with(Config::off()).await;
    let body = json!({"table": "orders"}).to_string();
    let (status, out) = post_with(&server, Some(ADMIN), &body).await;
    assert_eq!(status, 409, "{out}");
    assert!(
        out["error"].as_str().unwrap().contains("VITRAL_EXTERNAL_WRITES"),
        "the message says what to turn on: {out}"
    );
    assert_eq!(count(server.pool(), "SELECT count(*) FROM commits").await, 0);
    // The token is still checked first.
    assert_eq!(post_with(&server, None, "{}").await.0, 401);
    server.shutdown().await;
}

#[tokio::test]
async fn a_request_that_is_not_valid_is_a_400_and_writes_nothing() {
    let server = start("orders").await;
    let many: Vec<String> = (0..1001).map(|i| format!("id{i}")).collect();
    let bodies = [
        "not json".to_string(),
        "[]".to_string(),
        "{}".to_string(),
        json!({"table": ""}).to_string(),
        json!({"table": "*"}).to_string(),
        json!({"table": 5}).to_string(),
        json!({"table": "x".repeat(200)}).to_string(),
        json!({"table": "_auth_users"}).to_string(),
        json!({"table": "auth_sessions"}).to_string(),
        json!({"table": "orders", "tenantId": ""}).to_string(),
        json!({"table": "orders", "tenantId": "t".repeat(300)}).to_string(),
        json!({"table": "orders", "rebuild": "yes"}).to_string(),
        json!({"table": "orders", "surprise": true}).to_string(),
        json!({"table": "orders", "ids": ["a"]}).to_string(),
        json!({"table": "orders", "tenantId": "*", "ids": ["a"]}).to_string(),
        json!({"table": "orders", "tenantId": "A", "ids": []}).to_string(),
        json!({"table": "orders", "tenantId": "A", "ids": [""]}).to_string(),
        json!({"table": "orders", "tenantId": "A", "ids": ["i".repeat(300)]}).to_string(),
        json!({"table": "orders", "tenantId": "A", "ids": many}).to_string(),
    ];
    for body in bodies {
        let (status, out) = post_with(&server, Some(ADMIN), &body).await;
        let shown: String = body.chars().take(80).collect();
        assert_eq!(status, 400, "{shown}: {out}");
        assert!(out["error"].is_string(), "{shown}: {out}");
    }
    assert_eq!(count(server.pool(), "SELECT count(*) FROM commits").await, 0);
    server.shutdown().await;
}

fn gadget_sql(id: &str, tenant: &str) -> String {
    doc_sql("gadgets", id, tenant)
}

// A table that declares no index, so the only re-runs are the ones the hint asks for.
#[tokio::test]
async fn a_write_made_with_the_triggers_off_is_invisible_until_the_hint_names_its_rows() {
    let server = start("gadgets").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_get(&c, "o1", "gadgets", "o1", "A").await;
    sub_get(&c, "o2", "gadgets", "o2", "A").await;
    sub_get(&c, "ob", "gadgets", "o1", "B").await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &gadget_sql("o1", "A")).await;
    run(&mut psql, &gadget_sql("o2", "A")).await;

    fence(&server, &c).await;
    assert_eq!(c.results("o1").len(), 1, "nothing re-ran");
    assert!(c.results("o1")[0]["result"].is_null());
    let recorded = "SELECT count(*) FROM commits WHERE tenants <> '{fence}'";
    assert_eq!(count(server.pool(), recorded).await, 0);

    let out = hint(&server, json!({"table": "gadgets", "tenantId": "A", "ids": ["o1"]})).await;
    assert_eq!(out["scope"], "rows");
    c.wait_result("o1", |m| m["result"]["id"] == "o1", WAIT).await.unwrap();
    // The ids only limit the rebuild: the tenant's other readers re-run too, and another
    // tenant's do not.
    c.wait_result("o2", |m| m["result"]["id"] == "o2", WAIT).await.unwrap();
    quiesce(&server, &c).await;
    assert_eq!(c.results("ob").len(), 1, "tenant B read nothing of tenant A's");

    // The commit is numbered like any other, with an origin of its own, row by row, for tenant A.
    let commit = out["commit"].as_i64().unwrap();
    let row: (String, bool, Vec<String>, Option<i64>) =
        sqlx::query_as("SELECT origin, wide, tenants, num FROM commits WHERE id = $1")
            .bind(commit)
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!((row.0.as_str(), row.1, row.2), ("ext-hint", false, vec!["A".to_string()]));
    assert!(row.3.is_some(), "numbered");

    // A row that was deleted behind the engine's back: the hint still reaches its readers.
    run(&mut psql, "DELETE FROM documents WHERE table_name = 'gadgets' AND id = 'o1'").await;
    hint(&server, json!({"table": "gadgets", "tenantId": "A", "ids": ["o1"]})).await;
    c.wait_result("o1", |m| m["result"].is_null(), WAIT).await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn a_tenant_hint_re_runs_that_tenant_only() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "orders", "A").await;
    sub_list(&c, "b", "orders", "B").await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &order_sql("a1", "A")).await;
    run(&mut psql, &order_sql("b1", "B")).await;
    fence(&server, &c).await;
    assert_eq!((c.results("a").len(), c.results("b").len()), (1, 1));

    let out = hint(&server, json!({"table": "orders", "tenantId": "A"})).await;
    assert_eq!(out["scope"], "tenant");
    wait_ids(&c, "a", &["a1"]).await;
    quiesce(&server, &c).await;
    // The rebuild of tenant A's entries (orders declares an index) is announced for A too.
    assert_eq!(
        c.results("b").len(),
        1,
        "tenant B read nothing of tenant A's: {:?}",
        c.messages("b")
    );
    assert!(ids(&c.results("b")[0]).is_empty());

    hint(&server, json!({"table": "orders", "tenantId": "B", "rebuild": false})).await;
    wait_ids(&c, "b", &["b1"]).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_table_hint_re_runs_every_tenant_and_takes_the_exclusive_lock() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "orders", "A").await;
    sub_list(&c, "b", "orders", "B").await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &order_sql("a1", "A")).await;
    run(&mut psql, &order_sql("b1", "B")).await;

    let out = hint(&server, json!({"table": "orders"})).await;
    assert_eq!(out["scope"], "table");
    wait_ids(&c, "a", &["a1"]).await;
    wait_ids(&c, "b", &["b1"]).await;

    // Wide, and no tenant named: the commit that took the exclusive scope lock.
    let row: (String, bool, Vec<String>) =
        sqlx::query_as("SELECT origin, wide, tenants FROM commits WHERE id = $1")
            .bind(out["commit"].as_i64().unwrap())
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!((row.0.as_str(), row.1, row.2), ("ext-hint", true, vec![]));
    server.shutdown().await;
}

#[tokio::test]
async fn a_table_outside_the_allowlist_can_be_announced() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "g", "gadgets", "A").await;
    let mut psql = raw(&server).await;
    run(
        &mut psql,
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('gadgets', 'g1', 'A', '{\"id\":\"g1\",\"tenantId\":\"A\"}', 1)",
    )
    .await;
    fence(&server, &c).await;
    assert_eq!(c.results("g").len(), 1, "the capture does not watch this table");
    hint(&server, json!({"table": "gadgets", "tenantId": "A"})).await;
    wait_ids(&c, "g", &["g1"]).await;
    server.shutdown().await;
}

fn note_sql(id: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('notes', '{id}', 'A', '{{\"id\":\"{id}\",\"tenantId\":\"A\"}}', 1)"
    )
}

#[tokio::test]
async fn table_hints_are_delivered_with_the_table_wide_delay() {
    const DELAY: u64 = 5;
    let mut cfg = Config::parse("notes").unwrap();
    cfg.global_min_secs = DELAY;
    let server = start_with(cfg).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "notes", "A").await;
    let mut psql = raw_without_triggers(&server).await;

    // Taken before the first hint is sent, so it is never later than the moment the gate starts
    // its quiet period.
    let started = Instant::now();
    run(&mut psql, &note_sql("n1")).await;
    let first = hint(&server, json!({"table": "notes"})).await;
    wait_ids(&c, "s", &["n1"]).await;

    // The second one is written and numbered at once; the subscriber hears of it when the delay
    // is up, however slow the machine is.
    run(&mut psql, &note_sql("n2")).await;
    let second = hint(&server, json!({"table": "notes"})).await;
    wait_ids(&c, "s", &["n1", "n2"]).await;
    assert!(
        started.elapsed() >= Duration::from_secs(DELAY),
        "the second table-wide hint was held back for the delay, not delivered after {:?}",
        started.elapsed()
    );

    // Both are table-wide commits of the kind the gate spaces out.
    for out in [first, second] {
        let row: (bool, Vec<String>, Option<i64>) =
            sqlx::query_as("SELECT wide, tenants, num FROM commits WHERE id = $1")
                .bind(out["commit"].as_i64().unwrap())
                .fetch_one(server.pool())
                .await
                .unwrap();
        assert_eq!((row.0, row.1), (true, vec![]));
        assert!(row.2.is_some(), "numbered");
    }
    server.shutdown().await;
}

const ENTRIES: &str = "SELECT count(*) FROM index_entries WHERE table_name = 'items'";
const SEARCH_ROWS: &str = "SELECT count(*) FROM search_index WHERE table_name = 'items'";

async fn wait_count(pool: &PgPool, sql: &str, want: i64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let got = count(pool, sql).await;
        if got == want {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{sql}: wanted {want}, got {got}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn a_hint_rebuilds_the_index_and_search_entries_of_what_it_names() {
    let server = start("items").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "y", "itemsByKind", json!({"tenantId": "A", "kind": "y"})).await;
    sub(&c, "s", "searchItems", json!({"tenantId": "A", "text": "manzana"})).await;
    let mut psql = raw_without_triggers(&server).await;

    // A row nothing recorded has no entries: the index and the search see nothing.
    run(&mut psql, &item_sql("i1", "A", "x", "manzana roja")).await;
    fence(&server, &c).await;
    assert_eq!(count(pool, ENTRIES).await, 0);

    hint(&server, json!({"table": "items", "tenantId": "A", "ids": ["i1"]})).await;
    wait_ids(&c, "x", &["i1"]).await;
    wait_ids(&c, "s", &["i1"]).await;
    assert_eq!(count(pool, ENTRIES).await, 1);
    assert_eq!(count(pool, SEARCH_ROWS).await, 1);

    // The row changes again behind the engine's back: the entries are stale (still under `x`).
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{kind}', '\"y\"') \
         WHERE table_name = 'items' AND id = 'i1'",
    )
    .await;
    // Without a rebuild the subscribers re-run, against the entries as they are.
    let notify = hint(&server, json!({"table": "items", "tenantId": "A", "rebuild": false})).await;
    let note: (String,) = sqlx::query_as("SELECT origin FROM commits WHERE id = $1")
        .bind(notify["commit"].as_i64().unwrap())
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(note.0, "ext-notify");
    quiesce(&server, &c).await;
    fence(&server, &c).await;
    assert!(ids(c.results("y").last().unwrap()).is_empty(), "stale: the index still says `x`");
    assert_eq!(ids(c.results("x").last().unwrap()), ["i1"]);

    // With one, the index follows the row and the subscribers converge.
    hint(&server, json!({"table": "items", "tenantId": "A"})).await;
    wait_ids(&c, "y", &["i1"]).await;
    wait_ids(&c, "x", &[]).await;
    assert_eq!(count(pool, ENTRIES).await, 1, "the old key was replaced");

    // A row deleted behind the engine's back loses its entries. Another row of the tenant that
    // the hint does not name is not rebuilt with it: the hint lists ids, not the tenant.
    run(&mut psql, &item_sql("i2", "A", "x", "pera verde")).await;
    run(&mut psql, "DELETE FROM documents WHERE table_name = 'items' AND id = 'i1'").await;
    let gone = hint(&server, json!({"table": "items", "tenantId": "A", "ids": ["i1"]})).await;
    wait_count(pool, ENTRIES, 0).await;
    wait_count(pool, SEARCH_ROWS, 0).await;
    wait_ids(&c, "y", &[]).await;
    wait_ids(&c, "s", &[]).await;
    quiesce(&server, &c).await;
    assert_eq!(count(pool, ENTRIES).await, 0, "i2 was not named, so it was not rebuilt");
    assert_eq!(count(pool, SEARCH_ROWS).await, 0);
    let (changed,): (Value,) = sqlx::query_as("SELECT changed FROM commits WHERE id = $1")
        .bind(gone["commit"].as_i64().unwrap())
        .fetch_one(pool)
        .await
        .unwrap();
    let listed: Vec<&str> = changed
        .as_array()
        .unwrap()
        .iter()
        .map(|change| change["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["i1"], "the commit names the id, not the whole tenant: {changed}");
    server.shutdown().await;
}

/// Waits until the subscription has been pushed a result `n` times in all.
async fn wait_runs(c: &WsClient, id: &str, n: usize) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while c.results(id).len() < n {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{id} was pushed {} results, wanted {n}",
            c.results(id).len()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// A `rows` hint does not know what the write did to the row, so it re-runs every read of the
// tenant on that table, whatever the read looks at, and no other tenant's.
#[tokio::test]
async fn a_rows_hint_re_runs_every_reader_of_that_tenant_and_no_other() {
    let server = start("items").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    // Two readers of tenant A that look at different keys, one of tenant B, one by id.
    sub(&c, "ax", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "az", "itemsByKind", json!({"tenantId": "A", "kind": "z"})).await;
    sub(&c, "bx", "itemsByKind", json!({"tenantId": "B", "kind": "x"})).await;
    sub_get(&c, "get-a", "items", "other", "A").await;
    sub_get(&c, "get-b", "items", "other", "B").await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &item_sql("i1", "A", "x", "uno")).await;
    fence(&server, &c).await;

    // No rebuild: only the re-runs are in question.
    let out = hint(
        &server,
        json!({"table": "items", "tenantId": "A", "ids": ["i1"], "rebuild": false}),
    )
    .await;
    assert_eq!(out["scope"], "rows");
    for id in ["ax", "az", "get-a"] {
        wait_runs(&c, id, 2).await;
    }
    quiesce(&server, &c).await;
    for id in ["bx", "get-b"] {
        assert_eq!(c.results(id).len(), 1, "{id}: tenant B read nothing of tenant A's");
    }
    server.shutdown().await;
}

// The entries follow a row whose indexed value was changed, with the ids named.
#[tokio::test]
async fn a_rows_hint_follows_a_field_that_changed() {
    let server = start("items").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "y", "itemsByKind", json!({"tenantId": "A", "kind": "y"})).await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &item_sql("i1", "A", "x", "uno")).await;
    hint(&server, json!({"table": "items", "tenantId": "A", "ids": ["i1"]})).await;
    wait_ids(&c, "x", &["i1"]).await;
    quiesce(&server, &c).await;

    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{kind}', '\"y\"') \
         WHERE table_name = 'items' AND id = 'i1'",
    )
    .await;
    hint(&server, json!({"table": "items", "tenantId": "A", "ids": ["i1"]})).await;
    wait_ids(&c, "y", &["i1"]).await;
    wait_ids(&c, "x", &[]).await;
    assert_eq!(count(pool, ENTRIES).await, 1, "the old key was replaced");
    server.shutdown().await;
}

// The old value is not known, so a field that the write took away is no different: a reader
// of the key the row used to have re-runs.
#[tokio::test]
async fn a_rows_hint_reaches_an_index_reader_of_a_field_the_write_removed() {
    let server = start("items").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &item_sql("i1", "A", "x", "uno")).await;
    hint(&server, json!({"table": "items", "tenantId": "A", "ids": ["i1"]})).await;
    wait_ids(&c, "x", &["i1"]).await;
    quiesce(&server, &c).await;

    run(
        &mut psql,
        "UPDATE documents SET data = data - 'kind' WHERE table_name = 'items' AND id = 'i1'",
    )
    .await;
    // Without a rebuild the entries still say `x`: what is checked is that the reader re-ran.
    let runs = c.results("x").len();
    hint(
        &server,
        json!({"table": "items", "tenantId": "A", "ids": ["i1"], "rebuild": false}),
    )
    .await;
    wait_runs(&c, "x", runs + 1).await;
    quiesce(&server, &c).await;

    // With a rebuild the row has no `kind` any more and leaves the key.
    hint(&server, json!({"table": "items", "tenantId": "A", "ids": ["i1"]})).await;
    wait_ids(&c, "x", &[]).await;
    assert_eq!(count(pool, ENTRIES).await, 1, "the entry is under the missing value now");
    server.shutdown().await;
}

fn tagged_sql(id: &str, kind: &str) -> String {
    let doc = json!({"id": id, "tenantId": "A", "meta": {"kind": kind}}).to_string();
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('tagged', '{id}', 'A', '{doc}', 1)"
    )
}

#[tokio::test]
async fn a_rows_hint_reaches_a_reader_of_a_dotted_index_field() {
    let server = start("tagged").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "taggedByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "y", "taggedByKind", json!({"tenantId": "A", "kind": "y"})).await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &tagged_sql("t1", "x")).await;
    hint(&server, json!({"table": "tagged", "tenantId": "A", "ids": ["t1"]})).await;
    wait_ids(&c, "x", &["t1"]).await;
    quiesce(&server, &c).await;

    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{meta,kind}', '\"y\"') \
         WHERE table_name = 'tagged' AND id = 't1'",
    )
    .await;
    let runs = (c.results("x").len(), c.results("y").len());
    hint(
        &server,
        json!({"table": "tagged", "tenantId": "A", "ids": ["t1"], "rebuild": false}),
    )
    .await;
    wait_runs(&c, "x", runs.0 + 1).await;
    wait_runs(&c, "y", runs.1 + 1).await;
    quiesce(&server, &c).await;

    hint(&server, json!({"table": "tagged", "tenantId": "A", "ids": ["t1"]})).await;
    wait_ids(&c, "y", &["t1"]).await;
    wait_ids(&c, "x", &[]).await;
    server.shutdown().await;
}

// A row moved from tenant A to tenant B: each tenant's readers hear of it from a hint that
// names that tenant.
#[tokio::test]
async fn a_row_that_moved_between_tenants_needs_a_hint_for_each_tenant() {
    let server = start("items").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "a", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "b", "itemsByKind", json!({"tenantId": "B", "kind": "x"})).await;
    let mut psql = raw_without_triggers(&server).await;
    run(&mut psql, &item_sql("i1", "A", "x", "uno")).await;
    hint(&server, json!({"table": "items", "tenantId": "A", "ids": ["i1"]})).await;
    wait_ids(&c, "a", &["i1"]).await;
    quiesce(&server, &c).await;

    run(
        &mut psql,
        "UPDATE documents SET tenant_id = 'B', data = jsonb_set(data, '{tenantId}', '\"B\"') \
         WHERE table_name = 'items' AND id = 'i1'",
    )
    .await;
    for tenant in ["A", "B"] {
        hint(&server, json!({"table": "items", "tenantId": tenant, "ids": ["i1"]})).await;
    }
    wait_ids(&c, "a", &[]).await;
    wait_ids(&c, "b", &["i1"]).await;
    server.shutdown().await;
}
