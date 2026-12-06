//! `vitral_ext_hint`: a writer announces a change the triggers cannot see from inside its own
//! transaction (`src/extwrites.rs`, `src/exthint.rs`). It rides the capture's staging and its
//! COMMIT-time flush, so it commits or rolls back with the writer's own writes and is delivered
//! like `POST /admin/external-write`. Each test starts its own engine in its own schema with an
//! explicit configuration.
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use vitral::extwrites::Config;
use vitral::harness::{TestServer, WsClient};

use super::external_writes::{
    Low, WAIT, assert_staging_empty, count, dir, doc_sql, functions, ids, quiesce, raw, run, start,
    sub_list, wait_ids, wait_runs,
};

const ENTRIES: &str = "SELECT count(*) FROM index_entries WHERE table_name = 'items'";
const SEARCH_ROWS: &str = "SELECT count(*) FROM search_index WHERE table_name = 'items'";

/// A writer whose triggers are off: nothing it writes is recorded unless it says so.
async fn raw_without_triggers(server: &TestServer) -> PgConnection {
    let mut psql = raw(server).await;
    run(&mut psql, "ALTER TABLE documents DISABLE TRIGGER USER").await;
    psql
}

fn gadget_sql(id: &str, tenant: &str) -> String {
    doc_sql("gadgets", id, tenant)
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

async fn sub(c: &WsClient, id: &str, func: &str, args: Value) -> Value {
    let first = c.subscribe(id, func, args).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    first
}

async fn wait_count(pool: &PgPool, sql: &str, want: i64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let got = count(pool, sql).await;
        if got == want {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{sql}: {got}, wanted {want}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Long enough for the sequencer's tick (a second) to have numbered and delivered anything that
/// was going to be.
async fn a_while() {
    tokio::time::sleep(Duration::from_millis(2500)).await;
}

/// The commits written by `vitral_ext_hint` (or by the flush in its name), oldest first: origin,
/// whether wide, tenants and the `changed` list.
async fn hint_commits(pool: &PgPool) -> Vec<(String, bool, Vec<String>, Value)> {
    sqlx::query_as(
        "SELECT origin, wide, tenants, changed FROM commits \
         WHERE origin IN ('ext', 'ext-hint', 'ext-notify') ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Runs `sql` expecting an error, and returns its SQLSTATE and message.
async fn fails(conn: &mut PgConnection, sql: &str) -> (String, String) {
    let err = sqlx::raw_sql(sql).execute(conn).await.unwrap_err();
    let db = err.as_database_error().unwrap_or_else(|| panic!("{sql}: {err}"));
    (db.code().map(|c| c.to_string()).unwrap_or_default(), db.message().to_string())
}

#[tokio::test]
async fn a_hint_in_a_committed_transaction_re_runs_the_tenant_it_names_and_no_other() {
    let server = start("gadgets").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "gadgets", "A").await;
    sub_list(&c, "b", "gadgets", "B").await;
    let mut psql = raw_without_triggers(&server).await;

    // The write and its announcement commit together.
    run(
        &mut psql,
        &format!(
            "BEGIN; {}; SELECT vitral_ext_hint('gadgets', 'A'); COMMIT;",
            gadget_sql("g1", "A")
        ),
    )
    .await;
    wait_ids(&c, "a", &["g1"]).await;
    quiesce(&server, &c).await;
    a_while().await;
    assert_eq!(c.results("b").len(), 1, "tenant B read nothing of tenant A's");
    assert_staging_empty(server.pool()).await;

    // One commit, numbered like any other, with the origin of a hint and the tenant it names.
    let commits = hint_commits(server.pool()).await;
    assert_eq!(commits.len(), 1, "{commits:?}");
    let (origin, wide, tenants, changed) = &commits[0];
    assert_eq!((origin.as_str(), *wide, tenants.as_slice()), ("ext-hint", false, ["A".to_string()].as_slice()));
    assert_eq!(changed[0]["table"], "gadgets");
    assert_eq!(changed[0]["tenantId"], "A");
    assert_eq!(count(server.pool(), "SELECT count(*) FROM commits WHERE num IS NULL").await, 0);

    // Arguments by name, no rebuild: the origin says so.
    run(
        &mut psql,
        "SELECT vitral_ext_hint(table_name => 'gadgets', tenant_id => 'B', rebuild => false)",
    )
    .await;
    wait_runs(&c, "b", 2).await;
    let commits = hint_commits(server.pool()).await;
    assert_eq!(commits.last().unwrap().0, "ext-notify");
    server.shutdown().await;
}

#[tokio::test]
async fn a_transaction_that_rolls_back_announces_nothing() {
    let server = start("gadgets").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "gadgets", "A").await;
    let mut psql = raw_without_triggers(&server).await;

    run(
        &mut psql,
        &format!(
            "BEGIN; {}; SELECT vitral_ext_hint('gadgets', 'A'); SELECT vitral_ext_hint('gadgets'); ROLLBACK;",
            gadget_sql("g1", "A")
        ),
    )
    .await;
    a_while().await;
    assert_eq!(count(server.pool(), "SELECT count(*) FROM commits").await, 0);
    assert_staging_empty(server.pool()).await;
    assert_eq!(c.results("a").len(), 1, "no re-run: {:?}", c.messages("a"));

    // The same transaction, committed: the control that the path works.
    run(
        &mut psql,
        &format!("BEGIN; {}; SELECT vitral_ext_hint('gadgets', 'A'); COMMIT;", gadget_sql("g1", "A")),
    )
    .await;
    wait_ids(&c, "a", &["g1"]).await;

    // An error raised after the hint (here a failed statement) rolls it back with the rest.
    let (state, _) = fails(
        &mut psql,
        "BEGIN; SELECT vitral_ext_hint('gadgets', 'A'); SELECT 1 / 0; COMMIT;",
    )
    .await;
    assert_eq!(state, "22012");
    run(&mut psql, "ROLLBACK").await;
    assert_eq!(hint_commits(server.pool()).await.len(), 1);
    assert_staging_empty(server.pool()).await;
    server.shutdown().await;
}

#[tokio::test]
async fn ids_with_the_rebuild_make_a_write_the_triggers_did_not_see_visible_to_an_index_query() {
    let server = start("items").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "s", "searchItems", json!({"tenantId": "A", "text": "manzana"})).await;
    let mut psql = raw_without_triggers(&server).await;

    // Two rows written with the triggers off, one of them named: only it gets entries.
    run(
        &mut psql,
        &format!(
            "BEGIN; {}; {}; SELECT vitral_ext_hint('items', 'A', ARRAY['i1']); COMMIT;",
            item_sql("i1", "A", "x", "manzana roja"),
            item_sql("i2", "A", "x", "manzana verde")
        ),
    )
    .await;
    wait_ids(&c, "x", &["i1"]).await;
    wait_ids(&c, "s", &["i1"]).await;
    quiesce(&server, &c).await;
    assert_eq!(count(pool, ENTRIES).await, 1, "i2 was not named, so it was not rebuilt");
    assert_eq!(count(pool, SEARCH_ROWS).await, 1);

    // The commit names the id (the reconciler's list), for tenant A, and subscribers treat it as a
    // coarse change of the tenant: the hint has no idea what the write did to the row.
    let commits = hint_commits(pool).await;
    let first = &commits[0];
    assert_eq!((first.0.as_str(), first.1), ("ext-hint", false));
    assert_eq!(first.3.as_array().unwrap().len(), 1);
    assert_eq!(first.3[0]["id"], "i1");
    assert_eq!(first.3[0]["tenantId"], "A");
    assert_eq!(first.3[0]["before"], json!({"$unknown": true}));
    assert!(first.3[0]["after"].is_null());

    // Without the rebuild the subscribers re-run and the entries stay as they are.
    run(
        &mut psql,
        &format!(
            "BEGIN; {}; SELECT vitral_ext_hint('items', 'A', ARRAY['i3'], false); COMMIT;",
            item_sql("i3", "A", "x", "manzana dulce")
        ),
    )
    .await;
    quiesce(&server, &c).await;
    a_while().await;
    assert_eq!(count(pool, ENTRIES).await, 1, "ext-notify rebuilds nothing");
    assert_eq!(hint_commits(pool).await.last().unwrap().0, "ext-notify");

    // The rebuild brings in the rest of the tenant.
    run(&mut psql, "SELECT vitral_ext_hint('items', 'A')").await;
    wait_ids(&c, "x", &["i1", "i2", "i3"]).await;
    wait_count(pool, ENTRIES, 3).await;
    wait_count(pool, SEARCH_ROWS, 3).await;

    // A row deleted behind the engine's back, then named: its entries go.
    run(
        &mut psql,
        "BEGIN; DELETE FROM documents WHERE table_name = 'items' AND id = 'i1'; \
         SELECT vitral_ext_hint('items', 'A', ARRAY['i1', 'i1']); COMMIT;",
    )
    .await;
    wait_ids(&c, "x", &["i2", "i3"]).await;
    wait_count(pool, ENTRIES, 2).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_writer_mixing_raw_writes_and_a_hint_makes_one_commit_that_is_rebuilt() {
    let server = start("items").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    let mut psql = raw(&server).await;

    // A write the triggers do see, and a hint that asked for no rebuild, in one transaction: one
    // commit, and the reconciler rebuilds what it lists (the row the triggers saw, at least).
    run(
        &mut psql,
        &format!(
            "BEGIN; {}; SELECT vitral_ext_hint('items', 'A', ARRAY['i1'], false); COMMIT;",
            item_sql("i1", "A", "x", "manzana roja")
        ),
    )
    .await;
    wait_ids(&c, "x", &["i1"]).await;
    wait_count(pool, ENTRIES, 1).await;
    let commits = hint_commits(pool).await;
    assert_eq!(commits.iter().filter(|c| c.0 == "ext").count(), 1, "{commits:?}");
    assert!(commits.iter().all(|c| c.0 != "ext-notify"), "{commits:?}");
    quiesce(&server, &c).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_hint_without_a_tenant_is_table_wide() {
    // The delivery spacing is on here (the default is 10 seconds).
    const DELAY: u64 = 5;
    let mut cfg = Config::parse("notes").unwrap();
    cfg.global_min_secs = DELAY;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "notes", "A").await;
    sub_list(&c, "b", "notes", "B").await;
    let mut psql = raw_without_triggers(&server).await;
    let note = |id: &str, tenant: &str| doc_sql("notes", id, tenant);

    // Taken before the first hint, so it is never later than the start of the quiet period.
    let started = Instant::now();
    run(&mut psql, &format!("BEGIN; {}; SELECT vitral_ext_hint('notes'); COMMIT;", note("n1", "A"))).await;
    wait_ids(&c, "a", &["n1"]).await;
    wait_ids(&c, "b", &[]).await;

    // `*` as the tenant is the same thing, and the second one for the table is held for the delay.
    run(
        &mut psql,
        &format!("BEGIN; {}; SELECT vitral_ext_hint('notes', '*'); COMMIT;", note("n2", "B")),
    )
    .await;
    wait_ids(&c, "b", &["n2"]).await;
    assert!(
        started.elapsed() >= Duration::from_secs(DELAY),
        "the second table-wide hint was delivered after {:?}, not held back",
        started.elapsed()
    );

    // Both are table-wide commits, which took the exclusive scope lock, with no tenant named.
    let commits = hint_commits(server.pool()).await;
    assert_eq!(commits.len(), 2);
    for (origin, wide, tenants, changed) in commits {
        assert_eq!((origin.as_str(), wide, tenants.is_empty()), ("ext-hint", true, true));
        assert_eq!(changed[0]["tenantId"], "*");
        assert_eq!(changed[0]["id"], "*");
    }
    server.shutdown().await;
}

/// Advisory locks `conn`'s session holds in the capture's classes (scope 58234, tenant 58235):
/// (class, key, mode).
async fn held_locks(pool: &PgPool, pid: i32) -> Vec<(i32, i32, String)> {
    sqlx::query_as(
        "SELECT classid::int, objid::int, mode FROM pg_locks \
         WHERE locktype = 'advisory' AND pid = $1 AND granted AND classid IN (58234, 58235) \
         ORDER BY classid, objid",
    )
    .bind(pid)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_flush_takes_the_locks_of_the_scope_the_hint_names() {
    let server = start("notes").await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut psql).await.unwrap();

    // `SET CONSTRAINTS ALL IMMEDIATE` runs the flush inside the statement, so the locks it took can
    // be looked at before the transaction ends.
    run(&mut psql, "BEGIN; SET CONSTRAINTS ALL IMMEDIATE; SELECT vitral_ext_hint('notes', 'A')").await;
    let key: i32 = sqlx::query_scalar("SELECT vitral_tenant_key('A')").fetch_one(&mut psql).await.unwrap();
    assert_eq!(
        held_locks(pool, pid).await,
        vec![(58234, 0, "ShareLock".to_string()), (58235, key, "ExclusiveLock".to_string())],
        "a tenant hint: the shared scope lock and the tenant's"
    );
    run(&mut psql, "ROLLBACK").await;

    run(&mut psql, "BEGIN; SET CONSTRAINTS ALL IMMEDIATE; SELECT vitral_ext_hint('notes')").await;
    assert_eq!(
        held_locks(pool, pid).await,
        vec![(58234, 0, "ExclusiveLock".to_string())],
        "a table hint: the exclusive scope lock, like a table-wide raw write"
    );
    run(&mut psql, "ROLLBACK").await;
    assert_staging_empty(pool).await;
    server.shutdown().await;
}

#[tokio::test]
async fn the_caps_of_the_capture_apply_to_hints() {
    let mut cfg = Config::parse("notes").unwrap();
    cfg.tenant_cap = 2;
    cfg.txn_row_cap = 50;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    let mut psql = raw(&server).await;

    // More ids than the transaction row cap: the commit lists the tenant, not the ids.
    run(
        &mut psql,
        "SELECT vitral_ext_hint('notes', 'A', (SELECT array_agg('id' || g) FROM generate_series(1, 51) g))",
    )
    .await;
    // At the cap the ids are kept.
    run(
        &mut psql,
        "SELECT vitral_ext_hint('notes', 'A', (SELECT array_agg('id' || g) FROM generate_series(1, 50) g))",
    )
    .await;
    // More tenants than the tenant cap in one transaction: table-wide.
    run(
        &mut psql,
        "BEGIN; SELECT vitral_ext_hint('notes', 'A'); SELECT vitral_ext_hint('notes', 'B'); \
         SELECT vitral_ext_hint('notes', 'C'); COMMIT;",
    )
    .await;
    // Two are not too many.
    run(
        &mut psql,
        "BEGIN; SELECT vitral_ext_hint('notes', 'A'); SELECT vitral_ext_hint('notes', 'B'); COMMIT;",
    )
    .await;

    let commits = hint_commits(server.pool()).await;
    assert_eq!(commits.len(), 4);
    let shape = |i: usize| (commits[i].1, commits[i].2.clone(), commits[i].3.as_array().unwrap().len());
    assert_eq!(shape(0), (false, vec!["A".to_string()], 1), "collapsed to the tenant");
    assert_eq!(commits[0].3[0]["id"], "*");
    assert_eq!(shape(1), (false, vec!["A".to_string()], 50), "kept the ids");
    assert_eq!(shape(2), (true, vec![], 1), "too many tenants: table-wide");
    assert_eq!(shape(3), (false, vec!["A".to_string(), "B".to_string()], 2));
    server.shutdown().await;
}

#[tokio::test]
async fn a_role_needs_execute_on_the_function_and_keeps_it_across_a_reinstall() {
    let server = start("orders").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "orders", "A").await;
    let low = Low::create(&server, "hint", true, true).await;
    let mut psql = raw(&server).await;
    low.become_it(&mut psql).await;

    // Reachable schema, DML on `documents`, and no grant on the function: permission denied, and
    // nothing staged or announced.
    for call in [
        "SELECT vitral_ext_hint('orders', 'A')",
        "SELECT vitral_ext_hint('orders')",
        "SELECT vitral_ext_hint('orders', 'A', ARRAY['o1'], false)",
    ] {
        let (state, message) = fails(&mut psql, call).await;
        assert_eq!(state, "42501", "{call}: {message}");
        assert!(message.contains("permission denied for function vitral_ext_hint"), "{call}: {message}");
    }
    // The staging function behind it stays closed: the hint is the only door.
    let (state, _) = fails(&mut psql, "SELECT vitral_ext_stage('[]'::jsonb, '{}', true, 'ext-hint')").await;
    assert_eq!(state, "42501");
    a_while().await;
    assert_eq!(count(pool, "SELECT count(*) FROM commits").await, 0);
    assert_staging_empty(pool).await;

    // The operator grants it to this writer, and only this function.
    let grant = format!(
        "GRANT EXECUTE ON FUNCTION \"{}\".vitral_ext_hint(text, text, text[], boolean) TO \"{}\"",
        server.schema(),
        low.role
    );
    sqlx::raw_sql(&grant).execute(pool).await.unwrap();
    run(&mut psql, "SELECT vitral_ext_hint('orders', 'A')").await;
    wait_runs(&c, "a", 2).await;
    let (state, _) = fails(&mut psql, "SELECT vitral_ext_stage('[]'::jsonb, '{}', true, 'ext-hint')").await;
    assert_eq!(state, "42501", "the grant covers the hint and nothing else");
    // Still nothing for PUBLIC.
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM pg_proc p WHERE p.pronamespace = current_schema()::regnamespace \
             AND p.proname = 'vitral_ext_hint' AND (p.proacl IS NULL OR EXISTS \
               (SELECT 1 FROM aclexplode(p.proacl) a WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE'))",
        )
        .await,
        0
    );

    // The function runs as its owner: the writer's own rights do not reach the staging tables.
    let (state, _) = fails(&mut psql, "SELECT count(*) FROM ext_pending").await;
    assert_eq!(state, "42501");

    // An install that replaces the functions (a changed allowlist) keeps the grant, and the new
    // allowlist applies to the hint.
    let (state, message) = fails(&mut psql, "SELECT vitral_ext_hint('notes', 'A')").await;
    assert_eq!(state, "22023", "{message}");
    vitral::extwrites::ensure(pool, &Config::parse("orders,notes").unwrap()).await.unwrap();
    run(&mut psql, "SELECT vitral_ext_hint('notes', 'A')").await;
    run(&mut psql, "SELECT vitral_ext_hint('orders', 'A')").await;

    // Revoked, it is denied again.
    let revoke = grant.replace("GRANT EXECUTE", "REVOKE EXECUTE").replace(" TO ", " FROM ");
    sqlx::raw_sql(&revoke).execute(pool).await.unwrap();
    let (state, _) = fails(&mut psql, "SELECT vitral_ext_hint('orders', 'A')").await;
    assert_eq!(state, "42501");

    drop(psql);
    low.drop_it(pool).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_hint_that_is_not_valid_errors_and_stages_nothing() {
    let server = start("*").await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let many = |n: usize| format!("(SELECT array_agg('id' || g) FROM generate_series(1, {n}) g)");
    let bad: Vec<String> = vec![
        // The table: reserved, the capture's own marker, empty, null, too long, a control character.
        "SELECT vitral_ext_hint('_auth_users')".into(),
        "SELECT vitral_ext_hint('auth_sessions', 'A')".into(),
        "SELECT vitral_ext_hint('*')".into(),
        "SELECT vitral_ext_hint('')".into(),
        "SELECT vitral_ext_hint(NULL)".into(),
        "SELECT vitral_ext_hint(repeat('x', 129))".into(),
        "SELECT vitral_ext_hint('a' || chr(10) || 'b')".into(),
        "SELECT vitral_ext_hint('a' || chr(127))".into(),
        "SELECT vitral_ext_hint('a' || chr(133))".into(),
        // The tenant: empty, too long, a control character.
        "SELECT vitral_ext_hint('t', '')".into(),
        "SELECT vitral_ext_hint('t', repeat('x', 257))".into(),
        "SELECT vitral_ext_hint('t', 'a' || chr(9))".into(),
        // The ids: empty list, too many, no tenant (null or `*`), an empty, null, long or control id.
        "SELECT vitral_ext_hint('t', 'A', ARRAY[]::text[])".into(),
        format!("SELECT vitral_ext_hint('t', 'A', {})", many(1001)),
        "SELECT vitral_ext_hint('t', NULL, ARRAY['a'])".into(),
        "SELECT vitral_ext_hint('t', '*', ARRAY['a'])".into(),
        "SELECT vitral_ext_hint('t', 'A', ARRAY['a', ''])".into(),
        "SELECT vitral_ext_hint('t', 'A', ARRAY['a', NULL])".into(),
        "SELECT vitral_ext_hint('t', 'A', ARRAY[repeat('x', 257)])".into(),
        "SELECT vitral_ext_hint('t', 'A', ARRAY['a' || chr(31)])".into(),
    ];
    for call in &bad {
        let (state, message) = fails(&mut psql, call).await;
        assert_eq!(state, "22023", "{call}: {message}");
        assert!(message.starts_with("vitral_ext_hint: "), "{call}: {message}");
    }
    // The longest valid values are accepted, and so are 1000 ids and multi-byte text.
    for call in [
        "SELECT vitral_ext_hint(repeat('x', 128))".to_string(),
        "SELECT vitral_ext_hint('t', repeat('x', 256))".to_string(),
        "SELECT vitral_ext_hint('t', 'ñandú 日本語', ARRAY[repeat('y', 256), 'ñ'])".to_string(),
        format!("SELECT vitral_ext_hint('t', 'A', {})", many(1000)),
    ] {
        run(&mut psql, &call).await;
    }
    // Null for the tenant and the ids is the whole table, and a null `rebuild` is the default.
    run(&mut psql, "SELECT vitral_ext_hint('t', NULL, NULL, NULL)").await;

    // 128 bytes, not characters: 65 two-byte characters are too long.
    let (state, _) = fails(&mut psql, "SELECT vitral_ext_hint(repeat('ñ', 65))").await;
    assert_eq!(state, "22023");

    // Only the valid calls above committed anything, and nothing is left staged.
    assert_eq!(hint_commits(pool).await.len(), 5);
    assert_staging_empty(pool).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_table_the_allowlist_does_not_name_is_refused() {
    let server = start("orders").await;
    let mut psql = raw(&server).await;
    let (state, message) = fails(&mut psql, "SELECT vitral_ext_hint('notes', 'A')").await;
    assert_eq!(state, "22023");
    assert!(message.contains("VITRAL_EXTERNAL_WRITES"), "{message}");
    run(&mut psql, "SELECT vitral_ext_hint('orders', 'A')").await;
    assert_eq!(hint_commits(server.pool()).await.len(), 1);
    assert_staging_empty(server.pool()).await;
    server.shutdown().await;
}

/// The catalog as an install made before the function existed left it: the staging function with
/// three arguments, no `origin` column on `ext_pending`, no hint function, and a fingerprint that is
/// not this version's. (The engine does not write while it is in this state.)
async fn become_the_previous_install(pool: &PgPool, schema: &str) {
    let s = format!("\"{schema}\"");
    let sql = format!(
        "DROP FUNCTION {s}.vitral_ext_hint(text, text, text[], boolean); \
         DROP FUNCTION {s}.vitral_ext_stage(jsonb, text[], boolean, text); \
         CREATE FUNCTION {s}.vitral_ext_stage(p_changes jsonb, p_tenants text[], p_wide boolean) \
         RETURNS void LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, {s}, pg_temp AS $fn$ \
         DECLARE x text := pg_current_xact_id()::text; \
         BEGIN \
           INSERT INTO {s}.ext_pending (changes, tenants, wide) VALUES (p_changes, p_tenants, p_wide); \
           IF coalesce(current_setting('vitral.ext_mark', true), '') <> x THEN \
             PERFORM set_config('vitral.ext_mark', x, true); \
             INSERT INTO {s}.ext_mark DEFAULT VALUES; \
           END IF; \
         END $fn$; \
         REVOKE EXECUTE ON FUNCTION {s}.vitral_ext_stage(jsonb, text[], boolean) FROM PUBLIC; \
         ALTER TABLE {s}.ext_pending DROP COLUMN origin; \
         UPDATE {s}.schema_state SET hash = 'previous' WHERE name = 'ext_capture'"
    );
    sqlx::raw_sql(&sql).execute(pool).await.unwrap();
}

const STAGE_ARGS: &str = "SELECT coalesce(max(pronargs), 0)::bigint FROM pg_proc \
    WHERE proname = 'vitral_ext_stage' AND pronamespace = current_schema()::regnamespace";
const HINT_FUNCTIONS: &str = "SELECT count(*) FROM pg_proc WHERE proname = 'vitral_ext_hint' \
    AND pronamespace = current_schema()::regnamespace";
const ORIGIN_COLUMN: &str = "SELECT count(*) FROM information_schema.columns \
    WHERE table_schema = current_schema() AND table_name = 'ext_pending' AND column_name = 'origin'";

#[tokio::test]
async fn an_install_made_before_the_function_existed_gets_it_at_the_next_boot() {
    let mut server = start("gadgets").await;
    become_the_previous_install(server.pool(), server.schema()).await;
    assert_eq!(
        (count(server.pool(), HINT_FUNCTIONS).await, count(server.pool(), STAGE_ARGS).await),
        (0, 3)
    );
    assert_eq!(count(server.pool(), ORIGIN_COLUMN).await, 0);

    let mut cfg = Config::parse("gadgets").unwrap();
    cfg.global_min_secs = 0;
    server.restart_ext(&dir(), cfg).await.unwrap();

    let pool = server.pool();
    assert_eq!(count(pool, HINT_FUNCTIONS).await, 1);
    assert_eq!(count(pool, STAGE_ARGS).await, 4, "the old signature is gone, not left as an overload");
    assert_eq!(count(pool, ORIGIN_COLUMN).await, 1);
    let open: i64 = count(
        pool,
        "SELECT count(*) FROM pg_proc p WHERE p.pronamespace = current_schema()::regnamespace \
         AND p.proname LIKE 'vitral\\_%' \
         AND (p.proacl IS NULL OR EXISTS (SELECT 1 FROM aclexplode(p.proacl) a \
                                          WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE'))",
    )
    .await;
    assert_eq!(open, 0, "a function is executable by PUBLIC");
    // The new install is recorded.
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM schema_state WHERE name = 'ext_capture' AND hash <> 'previous'"
        )
        .await,
        1
    );

    // Both ways in work: the triggers, and the function.
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "gadgets", "A").await;
    let mut psql = raw(&server).await;
    run(&mut psql, &gadget_sql("g1", "A")).await;
    wait_ids(&c, "a", &["g1"]).await;
    let mut off = raw_without_triggers(&server).await;
    run(&mut off, &format!("{}; SELECT vitral_ext_hint('gadgets', 'A')", gadget_sql("g2", "A"))).await;
    wait_ids(&c, "a", &["g1", "g2"]).await;
    let origins: Vec<String> = hint_commits(pool).await.into_iter().map(|c| c.0).collect();
    assert_eq!(origins, ["ext", "ext-hint"]);
    assert_eq!(ids(&c.results("a").pop().unwrap()), ["g1", "g2"]);
    server.shutdown().await;
}

#[tokio::test]
async fn turning_the_feature_off_removes_the_function_and_an_older_staging_function() {
    let server = start("gadgets").await;
    let pool = server.pool();
    assert_eq!(count(pool, HINT_FUNCTIONS).await, 1);
    vitral::extwrites::ensure(pool, &Config::off()).await.unwrap();
    assert_eq!(functions(pool).await, 0);

    // An install of the previous version that is switched off by this one.
    vitral::extwrites::ensure(pool, &Config::parse("gadgets").unwrap()).await.unwrap();
    become_the_previous_install(pool, server.schema()).await;
    vitral::extwrites::ensure(pool, &Config::off()).await.unwrap();
    assert_eq!(functions(pool).await, 0);
    server.shutdown().await;
}
