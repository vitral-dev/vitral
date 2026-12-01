//! Read-only SQL access: per-table views, readers with tenants, permissions, and revocation.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection as _, PgConnection};
use vitral::harness::{TestServer, WsClient};
use vitral::sqlharden::{self, WatchLimits};
use vitral::sqlread::{self, SyncOutcome};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sqlread")
}

fn unique(prefix: &str) -> String {
    format!("{prefix}{}", ulid::Ulid::new().to_string().to_ascii_lowercase())
}

fn sqlstate(err: &sqlx::Error) -> Option<String> {
    err.as_database_error().and_then(|db| db.code().map(|c| c.to_string()))
}

/// Connects as the reader, with its password and without touching `search_path`: the role sets it.
async fn connect_as(role: &str, password: &str) -> Result<PgConnection, String> {
    let url = std::env::var("DATABASE_URL").unwrap();
    let opts = PgConnectOptions::from_str(&url)
        .unwrap()
        .username(role)
        .password(password);
    PgConnection::connect_with(&opts).await.map_err(|err| err.to_string())
}

async fn deal(c: &WsClient, id: &str, tenant: &str, doc: Value) {
    let r = c.mutate(id, "addDeal", json!({"tenantId": tenant, "doc": doc})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
}

#[tokio::test]
async fn readers_see_typed_views_filtered_by_tenant() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let read = sqlread::read_schema(server.schema());
    let registry = server.engine.registry_snapshot();

    // No readers means no read schema: startup created nothing.
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
        .bind(&read)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!exists);
    assert_eq!(sqlread::sync_on_boot(&pool, &registry).await.unwrap(), SyncOutcome::Off);

    let c = WsClient::connect(&server.url).await.unwrap();
    deal(&c, "a", "t1", json!({"title": "A", "amount": 1500.5, "won": true, "stage": "closed", "meta": {"source": "ads"}})).await;
    deal(&c, "b", "t1", json!({"title": "B", "amount": 20, "won": false, "stage": null, "meta": {"source": "web"}})).await;
    deal(&c, "c", "t2", json!({"title": "C", "amount": 7, "won": false, "stage": "open", "meta": {"source": "wa"}})).await;
    let r = c.mutate("n", "addNote", json!({"tenantId": "t1", "text": "hello"})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    // An old document whose type no longer matches: that column comes out NULL, the view does not break.
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('deals', 'legacy', 't1', '{\"id\":\"legacy\",\"tenantId\":\"t1\",\"title\":\"Z\",\"amount\":\"lots\",\"won\":\"yes\"}', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();

    let all_name = unique("r");
    let all = sqlread::create_reader(&pool, &registry, &all_name, None, &[], 3).await.unwrap();
    assert_eq!(all.schema, read);
    assert!(all.role.ends_with(&all_name), "{}", all.role);
    let t1 = sqlread::create_reader(&pool, &registry, &unique("r"), Some(vec!["t1".into()]), &["203.0.113.7".into()], 2)
        .await
        .unwrap();
    // The same name again: error, the password is not overwritten.
    assert!(matches!(
        sqlread::create_reader(&pool, &registry, &all_name, None, &[], 3).await,
        Err(sqlread::ReaderError::Exists(_))
    ));
    // Networks: they are normalized and an invalid one is rejected.
    assert_eq!(t1.allowed_ips, ["203.0.113.7/32"]);
    assert!(matches!(
        sqlread::create_reader(&pool, &registry, &unique("r"), None, &["not-an-ip".into()], 1).await,
        Err(sqlread::ReaderError::Invalid(_))
    ));
    let comment: Option<String> =
        sqlx::query_scalar("SELECT shobj_description(oid, 'pg_authid') FROM pg_roles WHERE rolname = $1")
            .bind(&t1.role)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(comment.unwrap(), sqlread::door_comment(&all.database, &t1.allowed_ips));
    let row = sqlread::set_reader_ips(&pool, &t1.role, &["10.0.0.0/8".into(), "10.1.2.3/8".into()]).await.unwrap();
    assert_eq!(row.allowed_ips, ["10.0.0.0/8"]);
    assert!(matches!(
        sqlread::set_reader_ips(&pool, "nobody", &[]).await,
        Err(sqlread::ReaderError::NotFound(_))
    ));

    // Reader for all tenants: typed columns, unqualified names (the role's search_path).
    let mut conn = connect_as(&all.role, &all.password).await.unwrap();
    type DealRow = (String, String, Option<String>, Option<f64>, Option<bool>, Option<String>, Option<Value>);
    let rows: Vec<DealRow> =
        sqlx::query_as(
            "SELECT id, \"tenantId\", title, amount::float8, won, stage, meta FROM deals ORDER BY title",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[0].1, "t1");
    assert_eq!(rows[0].2.as_deref(), Some("A"));
    assert_eq!(rows[0].3, Some(1500.5));
    assert_eq!(rows[0].4, Some(true));
    assert_eq!(rows[0].5.as_deref(), Some("closed"));
    assert_eq!(rows[0].6, Some(json!({"source": "ads"})));
    assert_eq!(rows[1].5, None, "stage null");
    let legacy = rows.iter().find(|r| r.0 == "legacy").unwrap();
    assert_eq!((legacy.3, legacy.4), (None, None), "{legacy:?}");
    let types: Vec<(String, String)> = sqlx::query_as(
        "SELECT column_name::text, data_type::text FROM information_schema.columns \
          WHERE table_schema = $1 AND table_name = 'deals' ORDER BY ordinal_position",
    )
    .bind(&read)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let types: Vec<(&str, &str)> = types.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    assert_eq!(
        types,
        [
            ("id", "text"),
            ("tenantId", "text"),
            ("amount", "numeric"),
            ("meta", "jsonb"),
            ("owner", "text"),
            ("stage", "text"),
            ("title", "text"),
            ("won", "boolean"),
            ("_doc", "jsonb"),
        ]
    );
    // `_documents` also includes tables without a defineTable.
    let notes: Vec<(String, Value)> =
        sqlx::query_as("SELECT \"tenantId\", _doc FROM _documents WHERE \"table\" = 'notes'")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].1["text"], "hello");

    // Nothing outside the views, and nothing that writes.
    let engine = format!("\"{}\"", server.schema());
    for sql in [
        format!("SELECT count(*) FROM {engine}.documents"),
        format!("SELECT count(*) FROM {engine}.api_keys"),
        format!("SELECT count(*) FROM {engine}.sql_readers"),
    ] {
        let err = sqlx::query(&sql).execute(&mut conn).await.unwrap_err().to_string();
        assert!(err.contains("permission denied"), "{sql}: {err}");
    }
    // Read-only session by default (even a temporary table fails)...
    let err = sqlx::query("CREATE TEMP TABLE x (a int)").execute(&mut conn).await.unwrap_err().to_string();
    assert!(err.contains("read-only transaction"), "{err}");
    // ...and no write permission even after turning it off.
    sqlx::query("SET default_transaction_read_only = off").execute(&mut conn).await.unwrap();
    let err = sqlx::query("DELETE FROM deals")
        .execute(&mut conn)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("permission denied"), "{err}");
    // With read-only turned off, permissions are what is left: no temporary tables, no large objects.
    let err = sqlx::query("CREATE TEMP TABLE x (a int)").execute(&mut conn).await.unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    let err = sqlx::query("SELECT lo_create(0)").execute(&mut conn).await.unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    let err = sqlx::query("SELECT lo_from_bytea(0, '\\x00'::bytea)").execute(&mut conn).await.unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    // The reader can lower its own limit. `ensure` puts it back to 30s.
    sqlx::query(&format!(
        "ALTER ROLE {} IN DATABASE {} SET statement_timeout = 0",
        sqlread::quote_ident(&all.role),
        sqlread::quote_ident(&all.database),
    ))
    .execute(&mut conn)
    .await
    .unwrap();
    vitral::sqlharden::ensure(&pool).await.unwrap();
    drop(conn);
    let mut conn = connect_as(&all.role, &all.password).await.unwrap();
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout").fetch_one(&mut conn).await.unwrap();
    assert_eq!(timeout, "30s");

    // Single-tenant reader: sees only its own tenant, in every view.
    let mut conn_t1 = connect_as(&t1.role, &t1.password).await.unwrap();
    let tenants: Vec<String> = sqlx::query_scalar("SELECT DISTINCT \"tenantId\" FROM deals")
        .fetch_all(&mut conn_t1)
        .await
        .unwrap();
    assert_eq!(tenants, ["t1"]);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM _documents WHERE \"tenantId\" <> 't1'")
        .fetch_one(&mut conn_t1)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // A role that is not a reader (the engine's) sees no rows through the views.
    let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM \"{read}\".deals"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // Same scenes: startup leaves the views alone. Different scenes: it rebuilds them and readers
    // keep their permissions.
    assert_eq!(sqlread::sync_on_boot(&pool, &registry).await.unwrap(), SyncOutcome::Unchanged);
    let mut changed: std::collections::BTreeMap<String, vitral::registry::TableSchema> =
        registry.tables().map(|(k, v)| (k.clone(), v.clone())).collect();
    changed.insert(
        "notes".into(),
        vitral::registry::TableSchema { fields: [("text".to_string(), vitral::registry::V::String)].into(), strict: true, protected: false },
    );
    assert_eq!(sqlread::sync(&pool, &changed, false).await.unwrap(), SyncOutcome::Rebuilt { views: 3 });
    drop(conn);
    let mut conn = connect_as(&all.role, &all.password).await.unwrap();
    let text: String = sqlx::query_scalar("SELECT text FROM notes").fetch_one(&mut conn).await.unwrap();
    assert_eq!(text, "hello");

    // Lost permissions (restore with --no-privileges): startup grants them back.
    sqlx::query(&format!("REVOKE ALL ON ALL TABLES IN SCHEMA \"{read}\" FROM \"{}\"", all.role))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(sqlread::sync(&pool, &changed, false).await.unwrap(), SyncOutcome::Unchanged);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM deals").fetch_one(&mut conn).await.unwrap();
    assert_eq!(n, 4);

    // Revoke: it stops seeing rows and can no longer log in.
    let listed = sqlread::list_readers(&pool).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|r| r.exists && r.login));
    assert_eq!(sqlread::revoke_reader(&pool, &all_name).await.unwrap(), all.role);
    let still = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM deals").fetch_one(&mut conn).await;
    assert!(!matches!(still, Ok(n) if n > 0), "{still:?}");
    assert!(connect_as(&all.role, &all.password).await.is_err());
    assert!(sqlread::revoke_reader(&pool, &all_name).await.is_err());
    sqlread::revoke_reader(&pool, &t1.role).await.unwrap();
    assert!(sqlread::list_readers(&pool).await.unwrap().is_empty());

    drop(conn_t1);
    server.shutdown().await;
    let admin = vitral::db::admin_pool(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    vitral::db::drop_schema(&admin, &read).await.unwrap();
}

/// The reader can no longer create a large object. The superuser creates one and assigns it to
/// the reader, and revoking still works (`DROP OWNED`): no logins, no role, and no row.
#[tokio::test]
async fn revoke_reader_that_owns_large_object() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let read = sqlread::read_schema(server.schema());
    let registry = server.engine.registry_snapshot();

    let name = unique("r");
    let reader = sqlread::create_reader(&pool, &registry, &name, None, &[], 3).await.unwrap();
    let mut conn = connect_as(&reader.role, &reader.password).await.unwrap();
    sqlx::query("SET default_transaction_read_only = off").execute(&mut conn).await.unwrap();
    let err = sqlx::query("SELECT lo_create(0)").execute(&mut conn).await.unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{err}");
    let oid: i32 = sqlx::query_scalar("SELECT lo_create(0)::int4").fetch_one(&pool).await.unwrap();
    assert!(oid > 0);
    sqlx::query(&format!(
        "ALTER LARGE OBJECT {oid} OWNER TO {}",
        sqlread::quote_ident(&reader.role)
    ))
    .execute(&pool)
    .await
    .unwrap();
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_largeobject_metadata m JOIN pg_roles r ON r.oid = m.lomowner WHERE r.rolname = $1)",
    )
    .bind(&reader.role)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(owned);

    assert_eq!(sqlread::revoke_reader(&pool, &name).await.unwrap(), reader.role);
    let gone: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
        .bind(&reader.role)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(gone);
    assert!(connect_as(&reader.role, &reader.password).await.is_err());
    assert!(sqlread::list_readers(&pool).await.unwrap().is_empty());

    drop(conn);
    server.shutdown().await;
    let admin = vitral::db::admin_pool(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    vitral::db::drop_schema(&admin, &read).await.unwrap();
}

/// Without `EXECUTE` on `pg_advisory_*` for PUBLIC (`create_reader` removes it), a reader cannot
/// take the engine's locks; the engine, which runs as their owner, can. And `revoke_reader` closes
/// the login before waiting for the readers lock. The database stays hardened.
#[tokio::test]
async fn reader_cannot_take_engine_locks_and_revoke_closes_login_before_waiting() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let read = sqlread::read_schema(server.schema());
    let registry = server.engine.registry_snapshot();
    let url = std::env::var("DATABASE_URL").unwrap();

    let name = unique("r");
    let reader = sqlread::create_reader(&pool, &registry, &name, None, &[], 3).await.unwrap();
    let mut conn = connect_as(&reader.role, &reader.password).await.unwrap();
    for call in [
        "pg_advisory_lock(7243003)",
        "pg_advisory_lock_shared(7243003)",
        "pg_try_advisory_lock(7243003)",
        "pg_advisory_xact_lock(7243003)",
        "pg_try_advisory_xact_lock(7243001)",
        "pg_advisory_lock(7243001, 0)",
        "pg_advisory_xact_lock_shared(7243001, 0)",
    ] {
        let err = sqlx::query(&format!("SELECT {call}")).execute(&mut conn).await.unwrap_err();
        let code = err.as_database_error().and_then(|db| db.code().map(|c| c.to_string()));
        assert_eq!(code.as_deref(), Some("42501"), "{call}: {err}");
    }

    // A reader does not hold the lock; even so, if someone holds it, revoking closes the login first.
    let mut holder = PgConnection::connect(&url).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(7243003)").execute(&mut holder).await.unwrap();
    let revoking = {
        let pool = pool.clone();
        let name = name.clone();
        tokio::spawn(async move { sqlread::revoke_reader(&pool, &name).await })
    };
    let mut closed = false;
    for _ in 0..30 {
        if connect_as(&reader.role, &reader.password).await.is_err() {
            closed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(closed, "the login should close while the lock is still held");
    assert!(!revoking.is_finished(), "the deletion waits for the lock");
    sqlx::query("SELECT pg_advisory_unlock(7243003)").execute(&mut holder).await.unwrap();
    assert_eq!(revoking.await.unwrap().unwrap(), reader.role);
    assert!(sqlread::list_readers(&pool).await.unwrap().is_empty());

    drop(conn);
    drop(holder);
    server.shutdown().await;
    let admin = vitral::db::admin_pool(&url).await.unwrap();
    vitral::db::drop_schema(&admin, &read).await.unwrap();
}

/// The catalog's lock signatures (except `pg_advisory_unlock_all`) are exactly
/// `ADVISORY_FUNCS`, including the `pg_try_advisory_*` variants. If a Postgres version
/// adds another one, this test flags it.
#[tokio::test]
async fn catalog_lock_signatures_match_engine() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')' \
           FROM pg_proc p \
           JOIN pg_namespace n ON n.oid = p.pronamespace \
          WHERE n.nspname = 'pg_catalog' \
            AND (p.proname LIKE 'pg\\_advisory\\_%' ESCAPE '\\' \
                 OR p.proname LIKE 'pg\\_try\\_advisory\\_%' ESCAPE '\\') \
            AND p.proname <> 'pg_advisory_unlock_all'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut got: Vec<&str> = rows.iter().map(String::as_str).collect();
    let mut want: Vec<&str> = vitral::sqlharden::ADVISORY_FUNCS.to_vec();
    got.sort_unstable();
    want.sort_unstable();
    assert_eq!(got, want);
    server.shutdown().await;
}

/// `script()` is idempotent: two passes through `raw_sql` do not fail and `check` stays ok.
#[tokio::test]
async fn hardening_script_can_run_twice() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let script = vitral::sqlharden::script();
    sqlx::raw_sql(&script).execute(&pool).await.unwrap();
    sqlx::raw_sql(&script).execute(&pool).await.unwrap();
    let state = vitral::sqlharden::check(&pool).await.unwrap();
    assert!(state.ok(), "{:?}", state.missing);
    assert!(state.can_lock);
    server.shutdown().await;
}

/// With readers present, a fresh startup restores `statement_timeout` if the reader lowered it.
#[tokio::test]
async fn startup_restores_reader_statement_timeout() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let registry = server.engine.registry_snapshot();
    let reader = sqlread::create_reader(&pool, &registry, &unique("r"), None, &[], 1)
        .await
        .unwrap();
    sqlx::query(&format!(
        "ALTER ROLE {} IN DATABASE {} SET statement_timeout = 0",
        sqlread::quote_ident(&reader.role),
        sqlread::quote_ident(&reader.database),
    ))
    .execute(&pool)
    .await
    .unwrap();

    let url = std::env::var("DATABASE_URL").unwrap();
    let schema = server.schema().to_string();
    let (pool2, _) = vitral::db::pool_for_app(&url, &schema, &schema)
        .await
        .unwrap();
    let root = std::env::temp_dir().join(format!("vitral-boot-{schema}"));
    std::fs::create_dir_all(&root).unwrap();
    let engine2 = vitral::subscribe::Engine::boot_with(
        pool2,
        &dir(),
        false,
        root.clone(),
        vitral::access::Mode::Enforce,
    )
    .await
    .unwrap();
    engine2.request_shutdown();

    let mut conn = connect_as(&reader.role, &reader.password).await.unwrap();
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(timeout, "30s");
    drop(conn);
    engine2.pool().close().await;
    let _ = std::fs::remove_dir_all(&root);
    server.shutdown().await;
}

fn grant_public_locks() -> String {
    let sigs = vitral::sqlharden::ADVISORY_FUNCS
        .iter()
        .chain(vitral::sqlharden::LO_FUNCS)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    format!("GRANT EXECUTE ON FUNCTION {sigs} TO PUBLIC")
}

/// A `CREATEROLE` role with its own database, like the cloud engine. It does not touch the shared
/// database except for the `pg_catalog` `EXECUTE`, which `script()` restores on the way out.
async fn cloud_reader_engine(
    admin: &sqlx::PgPool,
    url: &str,
    dbname: &str,
    engine_name: &str,
    password: &str,
) -> Result<sqlx::PgPool, String> {
    let _ = sqlx::query(&format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        sqlread::quote_ident(dbname)
    ))
    .execute(admin)
    .await;
    let _ = sqlx::query(&format!(
        "DROP ROLE IF EXISTS {}",
        sqlread::quote_ident(engine_name)
    ))
    .execute(admin)
    .await;
    sqlx::query(&format!(
        "CREATE ROLE {} LOGIN CREATEROLE NOINHERIT NOSUPERUSER NOCREATEDB NOREPLICATION NOBYPASSRLS PASSWORD {}",
        sqlread::quote_ident(engine_name),
        sqlread::quote_literal(password),
    ))
    .execute(admin)
    .await
    .map_err(|err| err.to_string())?;
    sqlx::query(&format!(
        "CREATE DATABASE {} OWNER {}",
        sqlread::quote_ident(dbname),
        sqlread::quote_ident(engine_name)
    ))
    .execute(admin)
    .await
    .map_err(|err| err.to_string())?;
    let opts = PgConnectOptions::from_str(url)
        .map_err(|err| err.to_string())?
        .username(engine_name)
        .password(password)
        .database(dbname);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .map_err(|err| err.to_string())?;
    vitral::db::apply_schema(&pool).await?;
    Ok(pool)
}

async fn super_on(url: &str, dbname: &str) -> Result<sqlx::PgPool, String> {
    let opts = PgConnectOptions::from_str(url)
        .map_err(|err| err.to_string())?
        .database(dbname);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .map_err(|err| err.to_string())
}

/// Old database (EXECUTE granted to PUBLIC again): an engine without superuser does not create the reader.
/// After `script()`, `check` is ok, the reader is created, and the engine can still take its lock.
#[tokio::test]
async fn without_superuser_no_readers_until_script() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is required");
    let admin = vitral::db::admin_pool(&url)
        .await
        .expect("DATABASE_URL is not a superuser");
    let suffix = ulid::Ulid::new().to_string().to_ascii_lowercase();
    let dbname = format!("h{}", &suffix[..11]);
    let engine_name = format!("e{}", &suffix[..11]);
    let password = format!("p{}", &suffix[..20]);
    let reader_short = "bi";
    let outcome = async {
        let pool = cloud_reader_engine(&admin, &url, &dbname, &engine_name, &password).await?;
        let admin_db = super_on(&url, &dbname).await?;
        let registry = vitral::registry::Registry::default();
        let role = sqlread::role_name(&dbname, reader_short)?;

        let mut unhardened = false;
        for _ in 0..5 {
            sqlx::query(&grant_public_locks())
                .execute(&admin_db)
                .await
                .map_err(|err| err.to_string())?;
            let pending = vitral::sqlharden::check(&admin_db).await?;
            if !pending.missing.iter().any(|item| item == "pg_advisory_lock(bigint)") {
                continue;
            }
            match sqlread::create_reader(&pool, &registry, reader_short, None, &[], 1).await {
                Err(sqlread::ReaderError::Unhardened(message)) => {
                    if !message.contains("pg_advisory_lock(bigint)") || !message.contains("vitral sql harden --print") {
                        return Err(format!("incomplete message: {message}"));
                    }
                    unhardened = true;
                    break;
                }
                Ok(_) => {
                    let now = vitral::sqlharden::check(&admin_db).await?;
                    let _ = sqlread::revoke_reader(&pool, reader_short).await;
                    if now.blocks_new_reader() {
                        return Err("create_reader created the reader while PUBLIC could still execute locks".into());
                    }
                }
                Err(err) => return Err(format!("expected Unhardened and got {err}")),
            }
        }
        if !unhardened {
            return Err("could not observe Unhardened: another process's script won the race five times".into());
        }
        let roles: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_roles WHERE rolname = $1")
            .bind(&role)
            .fetch_one(&admin_db)
            .await
            .map_err(|err| err.to_string())?;
        if roles != 0 {
            return Err(format!("role {role} was left behind"));
        }
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sql_readers WHERE role_name = $1")
            .bind(&role)
            .fetch_one(&pool)
            .await
            .map_err(|err| err.to_string())?;
        if rows != 0 {
            return Err(format!("the row for {role} was left behind"));
        }

        let script = vitral::sqlharden::script();
        sqlx::raw_sql(&script).execute(&admin_db).await.map_err(|err| err.to_string())?;
        let state = vitral::sqlharden::check(&pool).await?;
        if !state.ok() || !state.can_lock {
            return Err(format!("after the script: {state:?}"));
        }
        let issued = sqlread::create_reader(&pool, &registry, reader_short, None, &[], 1)
            .await
            .map_err(|err| err.to_string())?;
        sqlx::query("SELECT pg_advisory_xact_lock(7243003)")
            .execute(&pool)
            .await
            .map_err(|err| format!("the engine without superuser did not take its lock: {err}"))?;
        let _ = sqlread::revoke_reader(&pool, reader_short).await;
        drop(issued);
        pool.close().await;
        admin_db.close().await;
        Ok(())
    }
    .await;
    let _ = async {
        if let Ok(admin_db) = super_on(&url, &dbname).await {
            let _ = sqlx::raw_sql(&vitral::sqlharden::script())
                .execute(&admin_db)
                .await;
            admin_db.close().await;
        }
        let _ = sqlx::raw_sql(&vitral::sqlharden::script())
            .execute(&admin)
            .await;
    }
    .await;
    let reader_role = format!("{dbname}_{reader_short}");
    let _ = sqlx::query(&format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        sqlread::quote_ident(&dbname)
    ))
    .execute(&admin)
    .await;
    let _ = sqlx::query(&format!(
        "DROP ROLE IF EXISTS {}",
        sqlread::quote_ident(&reader_role)
    ))
    .execute(&admin)
    .await;
    let _ = sqlx::query(&format!(
        "DROP ROLE IF EXISTS {}",
        sqlread::quote_ident(&engine_name)
    ))
    .execute(&admin)
    .await;
    outcome.unwrap();
}

/// The attacks from the audit report, run as the reader, after `create_reader` (which hardens
/// the database in CI). A normal read still works.
#[tokio::test]
async fn reader_cannot_run_audit_report_attacks() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let registry = server.engine.registry_snapshot();
    let c = WsClient::connect(&server.url).await.unwrap();
    deal(
        &c,
        "a",
        "t1",
        json!({"title": "A", "amount": 1, "won": true, "stage": "open", "meta": {"source": "x"}}),
    )
    .await;

    let reader = sqlread::create_reader(&pool, &registry, &unique("atk"), None, &[], 3)
        .await
        .unwrap();
    let mut conn = connect_as(&reader.role, &reader.password).await.unwrap();

    // Normal read.
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM deals")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(n, 1);

    // The engine's advisory locks (and the neighboring signatures).
    for sql in [
        "SELECT pg_advisory_lock(7243003)",
        "SELECT pg_advisory_lock_shared(7243003)",
        "SELECT pg_try_advisory_lock(7243003)",
        "SELECT pg_advisory_xact_lock(7243003)",
        "SELECT pg_try_advisory_xact_lock(7243003)",
        "SELECT pg_advisory_lock(7243001, 0)",
        "SELECT pg_advisory_xact_lock_shared(7243001, 0)",
        "SELECT pg_try_advisory_lock_shared(7243003)",
        "SELECT pg_advisory_unlock(7243003)",
    ] {
        let err = sqlx::query(sql).execute(&mut conn).await.unwrap_err();
        assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{sql}: {err}");
    }

    // Large objects, with read-only turned off (permissions are what is left).
    sqlx::query("SET default_transaction_read_only = off")
        .execute(&mut conn)
        .await
        .unwrap();
    for sql in [
        "SELECT lo_create(0)",
        "SELECT lo_creat(0)",
        "SELECT lo_from_bytea(0, '\\x00'::bytea)",
        "SELECT lo_import('/etc/passwd')",
        "SELECT lo_import('/etc/passwd', 0)",
        "CREATE TEMP TABLE x (a int)",
    ] {
        let err = sqlx::query(sql).execute(&mut conn).await.unwrap_err();
        assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{sql}: {err}");
    }

    // The limits are USERSET: a SET in the session does take effect. The watchdog cancels anyway.
    for sql in [
        "SET statement_timeout = 0",
        "SET lock_timeout = 0",
        "SET idle_in_transaction_session_timeout = 0",
    ] {
        sqlx::query(sql).execute(&mut conn).await.unwrap();
    }
    let timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert!(
        timeout == "0" || timeout == "0ms" || timeout == "0s",
        "{timeout}"
    );

    let sleep =
        tokio::spawn(async move { sqlx::query("SELECT pg_sleep(30)").execute(&mut conn).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    sqlharden::watch(
        &pool,
        WatchLimits {
            active_cancel: Duration::ZERO,
            active_terminate: Duration::from_secs(60),
            idle_tx_terminate: Duration::from_secs(60),
        },
    )
    .await
    .unwrap();
    let slept = sleep.await.expect("join");
    let err = slept.expect_err("the watchdog should have cancelled pg_sleep");
    let state = sqlstate(&err);
    let text = err.to_string();
    assert!(
        state.as_deref() == Some("57014")
            || text.to_ascii_lowercase().contains("cancel")
            || text.contains("terminat"),
        "{state:?} {text}"
    );

    // Idle transaction: the watchdog cuts the session.
    let mut idle = connect_as(&reader.role, &reader.password).await.unwrap();
    sqlx::query("SET idle_in_transaction_session_timeout = 0")
        .execute(&mut idle)
        .await
        .unwrap();
    sqlx::query("BEGIN").execute(&mut idle).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    sqlharden::watch(
        &pool,
        WatchLimits {
            active_cancel: Duration::from_secs(60),
            active_terminate: Duration::from_secs(60),
            idle_tx_terminate: Duration::ZERO,
        },
    )
    .await
    .unwrap();
    let err = sqlx::query("SELECT 1")
        .execute(&mut idle)
        .await
        .unwrap_err();
    let text = err.to_string().to_ascii_lowercase();
    assert!(
        text.contains("terminat")
            || text.contains("closed")
            || text.contains("server")
            || text.contains("connection"),
        "{err}"
    );

    // If a reader does manage to take a lock (EXECUTE granted to that role), the watchdog removes
    // its login and cuts the session.
    sqlx::query(&format!(
        "GRANT EXECUTE ON FUNCTION pg_advisory_lock(bigint) TO {}",
        sqlread::quote_ident(&reader.role)
    ))
    .execute(&pool)
    .await
    .unwrap();
    let mut holder = connect_as(&reader.role, &reader.password).await.unwrap();
    sqlx::query("SET default_transaction_read_only = off")
        .execute(&mut holder)
        .await
        .ok();
    sqlx::query("SELECT pg_advisory_lock(7243003)")
        .execute(&mut holder)
        .await
        .unwrap();
    sqlharden::watch(
        &pool,
        WatchLimits {
            active_cancel: Duration::from_secs(60),
            active_terminate: Duration::from_secs(60),
            idle_tx_terminate: Duration::from_secs(60),
        },
    )
    .await
    .unwrap();
    let listed = sqlread::list_readers(&pool).await.unwrap();
    let row = listed.iter().find(|r| r.role == reader.role).unwrap();
    assert!(!row.login, "the watchdog should have removed the role's login");
    let err = sqlx::query("SELECT 1")
        .execute(&mut holder)
        .await
        .unwrap_err();
    let text = err.to_string().to_ascii_lowercase();
    assert!(
        text.contains("terminat")
            || text.contains("closed")
            || text.contains("server")
            || text.contains("connection"),
        "{err}"
    );
    // Cleanup: do not leave the EXECUTE or a half-removed role behind for other tests.
    let _ = sqlx::query(&format!(
        "REVOKE EXECUTE ON FUNCTION pg_advisory_lock(bigint) FROM {}",
        sqlread::quote_ident(&reader.role)
    ))
    .execute(&pool)
    .await;
    sqlread::revoke_reader(&pool, &reader.role).await.unwrap();

    let url = std::env::var("DATABASE_URL").unwrap();
    let read = sqlread::read_schema(server.schema());
    server.shutdown().await;
    let admin = vitral::db::admin_pool(&url).await.unwrap();
    vitral::db::drop_schema(&admin, &read).await.unwrap();
}
