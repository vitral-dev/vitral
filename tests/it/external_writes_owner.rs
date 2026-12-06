//! Who owns the capture objects, and who may use them (`ownership_problems` in
//! `src/extwrites.rs`): checked at start-up with the feature on, also when the fingerprint matches
//! and no DDL runs. The capture functions run as their owner, so another role that owns one, may
//! call one or may write a staging table is refused; a healthy install, and the roles the
//! operator granted `vitral_ext_hint` to, are not. Each test starts its own engine in its own
//! schema with an explicit configuration.
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use vitral::extwrites::{Config, ensure, ownership_problems};
use vitral::harness::TestServer;

use super::external_writes::{Low, count, dir, start};

/// The configuration `start` runs with (the limit on table-wide commits off), so that an install
/// made here has the fingerprint the server's own has and runs no DDL when it should not.
fn cfg(spec: &str) -> Config {
    let mut cfg = Config::parse(spec).unwrap();
    cfg.wide_lock_min_ms = 0;
    cfg
}

const STAGE: &str ="vitral_ext_stage(jsonb, text[], boolean)";
const HINT: &str = "vitral_ext_hint(text, text, text[], boolean)";

/// Runs `sql`. The running engine takes locks on these tables too, in its own order, so a change
/// of owner can be chosen as the victim of a deadlock: it is tried again.
async fn exec(pool: &PgPool, sql: &str) {
    for _ in 0..20 {
        match sqlx::raw_sql(sql).execute(pool).await {
            Ok(_) => return,
            Err(err) if err.as_database_error().and_then(|e| e.code()).as_deref() == Some("40P01") => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(err) => panic!("{err} in: {sql}"),
        }
    }
    panic!("deadlocked every time in: {sql}");
}

async fn me(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn problems(pool: &PgPool) -> Vec<String> {
    ownership_problems(pool).await.unwrap()
}

/// The statement a report asks the operator to run.
fn statement(problem: &str) -> &str {
    ["Run: ", "or a superuser: "]
        .iter()
        .find_map(|marker| problem.split_once(marker).map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no statement in: {problem}"))
}

/// Runs the statements of the report: they must work, and clear it.
async fn fix(pool: &PgPool, problems: &[String]) {
    for problem in problems {
        exec(pool, statement(problem)).await;
    }
}

async fn has_privilege(pool: &PgPool, sql: &str) -> bool {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// The roles a test creates belong to the whole cluster: they are dropped (what they own goes to the
/// test's role first) when the guard is, a failed test included.
#[derive(Default)]
struct Roles(Vec<String>);

impl Roles {
    async fn low(&mut self, server: &TestServer, kind: &str, usage: bool, dml: bool) -> Low {
        let low = Low::create(server, kind, usage, dml).await;
        self.0.push(low.role.clone());
        low
    }
}

impl Drop for Roles {
    fn drop(&mut self) {
        let roles = std::mem::take(&mut self.0);
        if roles.is_empty() {
            return;
        }
        let _ = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async {
                let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
                let Ok(mut conn) = PgConnection::connect(&url).await else {
                    return;
                };
                for role in roles.iter().rev() {
                    let _ = sqlx::raw_sql(&format!(
                        "REASSIGN OWNED BY \"{role}\" TO CURRENT_USER; \
                         DROP OWNED BY \"{role}\"; DROP ROLE IF EXISTS \"{role}\""
                    ))
                    .execute(&mut conn)
                    .await;
                }
            });
        })
        .join();
    }
}

/// A login role that is not a superuser and owns every table and function of the schema, as an
/// engine role does, with a pool of its own.
async fn engine_role(server: &TestServer, roles: &mut Roles) -> (String, PgPool) {
    let schema = server.schema();
    let eng = format!("ext_eng_{schema}");
    exec(
        server.pool(),
        &format!(
            "CREATE ROLE \"{eng}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD 'np'; \
             GRANT USAGE, CREATE ON SCHEMA \"{schema}\" TO \"{eng}\"; \
             GRANT EXECUTE ON FUNCTION pg_catalog.pg_advisory_xact_lock(integer, integer) TO \"{eng}\""
        ),
    )
    .await;
    roles.0.push(eng.clone());
    exec(
        server.pool(),
        &format!(
            "DO $do$ DECLARE r record; BEGIN \
               FOR r IN SELECT c.oid::regclass::text AS name FROM pg_class c \
                         WHERE c.relnamespace = '\"{schema}\"'::regnamespace AND c.relkind IN ('r', 'p') LOOP \
                 EXECUTE 'ALTER TABLE ' || r.name || ' OWNER TO \"{eng}\"'; \
               END LOOP; \
               FOR r IN SELECT c.oid::regclass::text AS name FROM pg_class c \
                         WHERE c.relnamespace = '\"{schema}\"'::regnamespace AND c.relkind = 'S' \
                           AND c.relname LIKE 'ext\\_wide\\_%' LOOP \
                 EXECUTE 'ALTER SEQUENCE ' || r.name || ' OWNER TO \"{eng}\"'; \
               END LOOP; \
               FOR r IN SELECT p.oid::regprocedure::text AS name FROM pg_proc p \
                         WHERE p.pronamespace = '\"{schema}\"'::regnamespace LOOP \
                 EXECUTE 'ALTER FUNCTION ' || r.name || ' OWNER TO \"{eng}\"'; \
               END LOOP; \
             END $do$"
        ),
    )
    .await;
    let url = std::env::var("DATABASE_URL").unwrap();
    let opts = vitral::db::options_for(&url, schema)
        .unwrap()
        .username(&eng)
        .password("np");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .unwrap();
    (eng, pool)
}

/// A normal install by the engine role, in the schema the engine created, has nothing to report,
/// and start-up (which finds the fingerprint it wants and runs no DDL) goes through.
#[tokio::test]
async fn a_normal_install_has_nothing_to_report() {
    let server = start("orders").await;
    let pool = server.pool();
    assert_eq!(problems(pool).await, Vec::<String>::new());
    let on = cfg("orders");
    ensure(pool, &on).await.unwrap();
    // A reinstall (another allowlist) leaves it healthy too.
    ensure(pool, &cfg("orders,notes")).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());
    server.shutdown().await;
}

/// The same for an engine role that is not a superuser (the usual deployment): it owns what it
/// installed, so neither the check at start-up nor a reinstall finds anything wrong.
#[tokio::test]
async fn a_healthy_install_by_a_role_that_is_not_a_superuser_is_accepted() {
    let server = start("orders").await;
    let mut roles = Roles::default();
    let (_, as_eng) = engine_role(&server, &mut roles).await;
    assert_eq!(problems(&as_eng).await, Vec::<String>::new());
    ensure(&as_eng, &cfg("orders")).await.unwrap();
    ensure(&as_eng, &cfg("orders,notes")).await.unwrap();
    assert_eq!(problems(&as_eng).await, Vec::<String>::new());
    as_eng.close().await;
    server.shutdown().await;
}

/// A function or table another role owns refuses the start and says which, who owns it and what to
/// run. The fingerprint is the right one, so the install runs no DDL: only the check sees it.
#[tokio::test]
async fn an_object_owned_by_another_role_refuses_the_start_and_is_named() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let engine = me(pool).await;
    let mut roles = Roles::default();
    let stranger = roles.low(&server, "stranger", false, false).await;
    exec(
        pool,
        &format!(
            "ALTER FUNCTION {STAGE} OWNER TO \"{r}\"; ALTER TABLE ext_pending OWNER TO \"{r}\"; \
             ALTER TABLE documents OWNER TO \"{r}\"; ALTER TABLE commits OWNER TO \"{r}\"",
            r = stranger.role
        ),
    )
    .await;

    let err = ensure(pool, &on).await.unwrap_err();
    assert!(err.starts_with("external writes:") && err.contains("refusing to start"), "{err}");
    for want in [
        format!("function \"{schema}\".vitral_ext_stage(") + "jsonb, text[], boolean) is owned by",
        format!("table \"{schema}\".ext_pending is owned by \"{}\"", stranger.role),
        format!("table \"{schema}\".documents is owned by \"{}\"", stranger.role),
        format!("table \"{schema}\".commits is owned by \"{}\"", stranger.role),
        format!("ALTER FUNCTION \"{schema}\".vitral_ext_stage(jsonb, text[], boolean) OWNER TO \"{engine}\""),
        format!("ALTER TABLE \"{schema}\".ext_pending OWNER TO \"{engine}\""),
        format!("ALTER TABLE \"{schema}\".documents OWNER TO \"{engine}\""),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    assert_eq!(problems(pool).await.len(), 4);
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
             WHERE t.tgname = 'vitral_ext_ins' AND c.relnamespace = current_schema()::regnamespace",
        )
        .await,
        1,
        "the refused start leaves the install in place"
    );

    // The statements it names work.
    fix(pool, &problems(pool).await).await;
    ensure(pool, &on).await.unwrap();
    server.shutdown().await;
}

/// Trusted owners, as `create_holders` trusts them: the schema's owner, the members of its owner
/// (and, on a schema owned by `pg_database_owner`, the database owner), and a role this one is a
/// member of when its members are all trusted. None of those is a false positive.
#[tokio::test]
async fn the_schema_owner_its_members_and_a_role_this_one_belongs_to_are_trusted() {
    let server = start("orders").await;
    let pool = server.pool();
    let engine = me(pool).await;
    let mut roles = Roles::default();
    let boss = roles.low(&server, "boss", false, false).await;
    let kid = roles.low(&server, "kid", false, false).await;
    let group = roles.low(&server, "group", false, false).await;
    let outsider = roles.low(&server, "outsider", false, false).await;
    exec(pool, &format!("GRANT \"{}\" TO \"{}\"", boss.role, kid.role)).await;

    // The schema is owned by `boss`, which owns a function; its member `kid` owns a table.
    exec(
        pool,
        &format!(
            "ALTER SCHEMA \"{s}\" OWNER TO \"{boss}\"; ALTER FUNCTION {STAGE} OWNER TO \"{boss}\"; \
             ALTER TABLE ext_mark OWNER TO \"{kid}\"",
            s = server.schema(),
            boss = boss.role,
            kid = kid.role
        ),
    )
    .await;
    assert_eq!(problems(pool).await, Vec::<String>::new());

    // A role this one is a member of can be the owner when nobody else is a member of it: this
    // role can act as it. (The test role is a superuser, for which `pg_has_role` says yes about
    // anybody; the check does not use it.)
    exec(
        pool,
        &format!(
            "ALTER FUNCTION {HINT} OWNER TO \"{g}\"; GRANT \"{g}\" TO \"{engine}\"",
            g = group.role
        ),
    )
    .await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    // Another member of it can act as the owner too, so it is not accepted any more.
    exec(pool, &format!("GRANT \"{}\" TO \"{}\"", group.role, outsider.role)).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("vitral_ext_hint") && found[0].contains(&group.role), "{found:?}");
    exec(pool, &format!("REVOKE \"{}\" FROM \"{}\"", group.role, outsider.role)).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    // Not a member any more, and not related to the schema's owner: a stranger's.
    exec(pool, &format!("REVOKE \"{}\" FROM \"{engine}\"", group.role)).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("vitral_ext_hint") && found[0].contains(&group.role), "{found:?}");
    exec(pool, &format!("ALTER FUNCTION {HINT} OWNER TO \"{engine}\"")).await;

    // A schema owned by `pg_database_owner`, as `public` is on PostgreSQL 15+: the database
    // owner's objects pass, another role's do not.
    exec(pool, &format!("ALTER SCHEMA \"{}\" OWNER TO pg_database_owner", server.schema())).await;
    assert_eq!(problems(pool).await.len(), 2, "boss's function and kid's table are strangers' now");
    exec(
        pool,
        &format!(
            "ALTER FUNCTION {STAGE} OWNER TO \"{engine}\"; ALTER TABLE ext_mark OWNER TO \"{engine}\""
        ),
    )
    .await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    exec(
        pool,
        &format!(
            "ALTER FUNCTION {STAGE} OWNER TO \"{o}\"",
            o = outsider.role
        ),
    )
    .await;
    assert_eq!(problems(pool).await.len(), 1);

    exec(
        pool,
        &format!(
            "ALTER FUNCTION {STAGE} OWNER TO \"{engine}\"; ALTER SCHEMA \"{}\" OWNER TO \"{engine}\"",
            server.schema()
        ),
    )
    .await;
    server.shutdown().await;
}

/// On a schema owned by `pg_database_owner` the database owner's objects pass for an engine role
/// that is somebody else (and is not a member of the database owner), and only for as long as the
/// schema has that owner.
#[tokio::test]
async fn the_database_owner_is_trusted_for_a_schema_it_owns_through_pg_database_owner() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let mut roles = Roles::default();
    let (eng, as_eng) = engine_role(&server, &mut roles).await;
    let stranger = roles.low(&server, "stranger", false, false).await;
    let db_owner: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(datdba)::text FROM pg_database WHERE datname = current_database()",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_ne!(db_owner, eng);

    exec(
        pool,
        &format!(
            "ALTER SCHEMA \"{schema}\" OWNER TO pg_database_owner; \
             ALTER FUNCTION {STAGE} OWNER TO \"{db_owner}\"; ALTER TABLE ext_pending OWNER TO \"{db_owner}\""
        ),
    )
    .await;
    assert_eq!(problems(&as_eng).await, Vec::<String>::new());
    ensure(&as_eng, &cfg("orders")).await.unwrap();
    // Another role's object is not the database owner's.
    exec(pool, &format!("ALTER FUNCTION {HINT} OWNER TO \"{}\"", stranger.role)).await;
    let found = problems(&as_eng).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("vitral_ext_hint") && found[0].contains(&stranger.role), "{found:?}");
    // Take the schema from `pg_database_owner`: the database owner is a stranger to this role.
    exec(
        pool,
        &format!(
            "ALTER FUNCTION {HINT} OWNER TO \"{eng}\"; ALTER SCHEMA \"{schema}\" OWNER TO \"{eng}\""
        ),
    )
    .await;
    assert_eq!(problems(&as_eng).await.len(), 2);
    as_eng.close().await;
    server.shutdown().await;
}

/// A grant on a capture function (to PUBLIC or a role) or a write privilege on a staging table is
/// reported with the `REVOKE` that closes it. `EXECUTE` on `vitral_ext_hint` for a role is the
/// operator's grant and is accepted; `SELECT` on a staging table changes nothing.
#[tokio::test]
async fn an_extra_grant_is_reported_and_the_hint_grant_is_not() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let loader = roles.low(&server, "loader", true, false).await;
    let role = format!("\"{}\"", loader.role);

    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {HINT} TO {role}; GRANT SELECT ON ext_pending TO {role}")).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();

    exec(
        pool,
        &format!(
            "GRANT EXECUTE ON FUNCTION {STAGE} TO PUBLIC; GRANT INSERT, UPDATE ON ext_pending TO {role}; \
             GRANT EXECUTE ON FUNCTION vitral_ext_flush() TO {role}"
        ),
    )
    .await;
    // What the install cannot undo is refused before it runs; `PUBLIC` is the install's to close.
    let err = ensure(pool, &on).await.unwrap_err();
    for want in [
        "nothing was installed or changed".to_string(),
        format!("{role} can EXECUTE function \"{schema}\".vitral_ext_flush()"),
        format!("{role} has INSERT, UPDATE on table \"{schema}\".ext_pending"),
        format!("REVOKE INSERT, UPDATE ON TABLE \"{schema}\".ext_pending FROM {role}"),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    assert!(!err.contains("PUBLIC can EXECUTE"), "{err}");
    let found = problems(pool).await;
    assert_eq!(found.len(), 3, "{found:?}");
    exec(
        pool,
        &format!(
            "REVOKE INSERT, UPDATE ON ext_pending FROM {role}; \
             REVOKE EXECUTE ON FUNCTION vitral_ext_flush() FROM {role}"
        ),
    )
    .await;
    // Only `PUBLIC` is left, which the install closes itself, on functions this role owns. The
    // fingerprint is the right one, so a start would run no DDL: it runs the install in full.
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains(&format!("PUBLIC can EXECUTE function \"{schema}\".vitral_ext_stage("))
            && found[0].contains(&format!(
                "REVOKE EXECUTE ON FUNCTION \"{schema}\".vitral_ext_stage(jsonb, text[], boolean) FROM PUBLIC"
            )),
        "{found:?}"
    );
    // PUBLIC on the hint function is not the operator's grant to a role.
    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {HINT} TO PUBLIC")).await;
    assert_eq!(problems(pool).await.len(), 2);
    ensure(pool, &on).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());
    // The grant of the hint function to the loader is kept.
    assert!(
        has_privilege(pool, &format!("SELECT has_function_privilege('{}', '{HINT}', 'EXECUTE')", loader.role)).await
    );
    server.shutdown().await;
}

/// A role the engine is a member of is not trusted with a grant: every other member of it holds the
/// privilege too (the usual case on a hosted platform, where the admin role is a member of the API
/// roles and default privileges grant them everything). Membership alone, the hint grant to it and
/// an owner nobody else is a member of are not reported.
#[tokio::test]
async fn a_grant_to_a_role_the_engine_is_a_member_of_is_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let engine = me(pool).await;
    let mut roles = Roles::default();
    let app = roles.low(&server, "app_rw", true, false).await;
    let member = roles.low(&server, "member", true, false).await;
    let app_q = format!("\"{}\"", app.role);
    exec(pool, &format!("GRANT {app_q} TO \"{engine}\"; GRANT {app_q} TO \"{}\"", member.role)).await;

    // Membership is nothing; the hint grant to the group is the operator's.
    assert_eq!(problems(pool).await, Vec::<String>::new());
    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {HINT} TO {app_q}")).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();

    exec(
        pool,
        &format!(
            "GRANT EXECUTE ON FUNCTION {STAGE} TO {app_q}; GRANT INSERT, UPDATE ON ext_pending TO {app_q}; \
             GRANT UPDATE ON ext_reconcile_state TO {app_q}"
        ),
    )
    .await;
    let err = ensure(pool, &on).await.unwrap_err();
    for want in [
        format!("{app_q} can EXECUTE function \"{schema}\".vitral_ext_stage("),
        format!("{app_q} has INSERT, UPDATE on table \"{schema}\".ext_pending"),
        format!("{app_q} has UPDATE on table \"{schema}\".ext_reconcile_state"),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    let found = problems(pool).await;
    assert_eq!(found.len(), 3, "{found:?}");
    fix(pool, &found).await;
    ensure(pool, &on).await.unwrap();

    // The group may own a function while the engine is the only other member; not once anybody
    // else is, because that role can replace it.
    exec(pool, &format!("REVOKE {app_q} FROM \"{}\"", member.role)).await;
    exec(pool, &format!("ALTER FUNCTION {STAGE} OWNER TO {app_q}")).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    exec(pool, &format!("GRANT {app_q} TO \"{}\"", member.role)).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("vitral_ext_stage") && found[0].contains(&format!("owned by {app_q}")), "{found:?}");
    exec(pool, &format!("ALTER FUNCTION {STAGE} OWNER TO \"{engine}\"")).await;
    server.shutdown().await;
}

/// A privilege on single columns writes the table as much as one on the whole table. Column
/// privileges on `documents` (the writers') and the reads are not reported. (Membership of
/// `pg_write_all_data` is cluster-wide: `external_writes_watchdog.rs`, which runs one test at a
/// time, covers it.)
#[tokio::test]
async fn column_privileges_are_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let col = roles.low(&server, "colw", true, false).await;
    let col_q = format!("\"{}\"", col.role);

    // Healthy: a writer with column privileges on `documents`, a reader of one column.
    exec(
        pool,
        &format!(
            "GRANT INSERT (data), UPDATE (data) ON documents TO {col_q}; \
             GRANT SELECT (cursor) ON ext_reconcile_state TO {col_q}"
        ),
    )
    .await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();

    exec(
        pool,
        &format!(
            "GRANT INSERT (changes) ON ext_pending TO {col_q}; \
             GRANT UPDATE (cursor) ON ext_reconcile_state TO {col_q}; \
             GRANT INSERT (table_name, id, attempts) ON ext_reconcile_skipped TO {col_q}"
        ),
    )
    .await;
    let err = ensure(pool, &on).await.unwrap_err();
    for want in [
        format!("{col_q} has INSERT (\"changes\") on table \"{schema}\".ext_pending"),
        format!("REVOKE INSERT (\"changes\") ON TABLE \"{schema}\".ext_pending FROM {col_q}"),
        format!("{col_q} has UPDATE (\"cursor\") on table \"{schema}\".ext_reconcile_state"),
        format!("REVOKE INSERT (\"table_name\", \"id\", \"attempts\") ON TABLE \"{schema}\".ext_reconcile_skipped FROM {col_q}"),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    let found = problems(pool).await;
    assert_eq!(found.len(), 3, "{found:?}");
    fix(pool, &found).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    assert!(
        has_privilege(
            pool,
            &format!("SELECT has_column_privilege('{}', 'documents', 'data', 'INSERT')", col.role)
        )
        .await,
        "the writer's column privilege on documents is untouched"
    );
    ensure(pool, &on).await.unwrap();
    server.shutdown().await;
}

/// The writers' DML on `documents` is not looked at, but `TRIGGER` on it is (a trigger runs as
/// whoever writes next, the capture's owner among them), and so is any write on `commits` and
/// `UPDATE` on the sequences of the capture's tables (`setval` stops every write that takes a
/// number from them). `USAGE` on those sequences changes nothing; on the two of the limit on
/// table-wide commits it does (`nextval` inflates the count of commits that waited).
#[tokio::test]
async fn trigger_on_documents_writes_on_commits_and_update_on_sequences_are_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let writer = roles.low(&server, "writer", true, true).await;
    let w = format!("\"{}\"", writer.role);
    assert_eq!(problems(pool).await, Vec::<String>::new(), "DML on documents is the writers'");

    exec(pool, &format!("GRANT ALL ON documents TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    assert!(
        err.contains(&format!("{w} has TRIGGER on table \"{schema}\".documents"))
            && err.contains(&format!("REVOKE TRIGGER ON TABLE \"{schema}\".documents FROM {w}")),
        "{err}"
    );
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    fix(pool, &found).await;
    assert!(has_privilege(pool, &format!("SELECT has_table_privilege('{}', 'documents', 'INSERT')", writer.role)).await);
    assert!(!has_privilege(pool, &format!("SELECT has_table_privilege('{}', 'documents', 'TRIGGER')", writer.role)).await);
    assert_eq!(problems(pool).await, Vec::<String>::new());

    exec(
        pool,
        &format!(
            "GRANT INSERT, TRIGGER ON commits TO {w}; \
             GRANT USAGE ON ALL SEQUENCES IN SCHEMA \"{schema}\" TO {w}"
        ),
    )
    .await;
    let found = problems(pool).await;
    // `USAGE` on the sequences of the staging tables and of `commits` is not reported; on the two
    // of the limit on table-wide commits it is (`nextval` moves them).
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(found[0].contains(&format!("{w} has INSERT, TRIGGER on table \"{schema}\".commits")), "{found:?}");
    for name in ["ext_wide_last", "ext_wide_throttled"] {
        assert!(
            found.iter().any(|p| p.contains(&format!("{w} has USAGE on sequence \"{schema}\".{name}"))),
            "{name}: {found:?}"
        );
    }
    exec(pool, &format!("REVOKE USAGE ON SEQUENCE ext_wide_last, ext_wide_throttled FROM {w}")).await;
    assert_eq!(problems(pool).await.len(), 1);

    exec(pool, &format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA \"{schema}\" TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    assert!(
        err.contains(&format!("{w} has UPDATE on sequence \"{schema}\".ext_pending_seq_seq"))
            && err.contains(&format!("REVOKE UPDATE ON SEQUENCE \"{schema}\".ext_pending_seq_seq FROM {w}")),
        "{err}"
    );
    let found = problems(pool).await;
    // `ext_pending`'s, the two of `commits`, and the two of the limit on table-wide commits.
    assert_eq!(found.len(), 6, "{found:?}");
    fix(pool, &found).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();
    server.shutdown().await;
}

/// The two sequences that hold the state of the limit on table-wide commits (`ext_wide_last`,
/// `ext_wide_throttled`): a role that can `setval` one can push the time into the future (every
/// table-wide commit then sleeps) or back to the past (no spacing at all), and whoever owns one can
/// do the same. They follow no table, so their owner is looked at, unlike the one of a column.
#[tokio::test]
async fn the_sequences_of_the_wide_commit_limit_are_checked_for_grants_and_owner() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let engine = me(pool).await;
    let mut roles = Roles::default();
    let writer = roles.low(&server, "writer", true, true).await;
    let w = format!("\"{}\"", writer.role);
    assert_eq!(problems(pool).await, Vec::<String>::new());

    // Reading them is not reported; `UPDATE` (`setval`) and `USAGE` (`nextval`, which inflates the
    // count of commits that waited and moves the time of the last by a millisecond) are.
    exec(pool, &format!("GRANT SELECT ON SEQUENCE ext_wide_last, ext_wide_throttled TO {w}")).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    exec(pool, &format!("GRANT UPDATE ON SEQUENCE ext_wide_last, ext_wide_throttled TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    for name in ["ext_wide_last", "ext_wide_throttled"] {
        assert!(
            err.contains(&format!("{w} has UPDATE on sequence \"{schema}\".{name}"))
                && err.contains(&format!("REVOKE UPDATE ON SEQUENCE \"{schema}\".{name} FROM {w}")),
            "{name}: {err}"
        );
    }
    let found = problems(pool).await;
    assert_eq!(found.len(), 2, "{found:?}");
    fix(pool, &found).await;
    assert!(!has_privilege(
        pool,
        &format!("SELECT has_sequence_privilege('{}', 'ext_wide_last', 'UPDATE')", writer.role)
    )
    .await);
    assert_eq!(problems(pool).await, Vec::<String>::new());

    exec(pool, &format!("GRANT USAGE ON SEQUENCE ext_wide_last, ext_wide_throttled TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    for name in ["ext_wide_last", "ext_wide_throttled"] {
        assert!(
            err.contains(&format!("{w} has USAGE on sequence \"{schema}\".{name}"))
                && err.contains(&format!("REVOKE USAGE ON SEQUENCE \"{schema}\".{name} FROM {w}")),
            "{name}: {err}"
        );
    }
    let found = problems(pool).await;
    assert_eq!(found.len(), 2, "{found:?}");
    fix(pool, &found).await;
    assert!(!has_privilege(
        pool,
        &format!("SELECT has_sequence_privilege('{}', 'ext_wide_throttled', 'USAGE')", writer.role)
    )
    .await);
    assert!(
        has_privilege(
            pool,
            &format!("SELECT has_sequence_privilege('{}', 'ext_wide_throttled', 'SELECT')", writer.role)
        )
        .await,
        "reading stays"
    );
    assert_eq!(problems(pool).await, Vec::<String>::new());

    // A stranger that owns one is refused, and the statement it names works.
    exec(pool, &format!("ALTER SEQUENCE ext_wide_throttled OWNER TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    assert!(
        err.contains(&format!("sequence \"{schema}\".ext_wide_throttled is owned by {w}"))
            && err.contains(&format!(
                "ALTER SEQUENCE \"{schema}\".ext_wide_throttled OWNER TO \"{engine}\""
            )),
        "{err}"
    );
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    fix(pool, &found).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();
    server.shutdown().await;
}

/// After a restore with `--no-privileges` (what `vitral backup restore` runs) every function has no
/// ACL at all (`proacl` is NULL), which is `EXECUTE` for PUBLIC, and the fingerprint is the right
/// one, so a plain install runs no DDL. The start finds only what the install itself puts right,
/// on functions this role owns, and runs it in full instead of refusing.
#[tokio::test]
async fn a_restore_without_privileges_is_put_right_by_the_start() {
    let server = start("orders").await;
    let pool = server.pool();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let loader = roles.low(&server, "loader", true, false).await;
    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {HINT} TO \"{}\"", loader.role)).await;
    exec(
        pool,
        "UPDATE pg_proc SET proacl = NULL WHERE proname LIKE 'vitral\\_%' \
         AND pronamespace = current_schema()::regnamespace",
    )
    .await;
    assert_eq!(
        count(
            pool,
            "SELECT count(*) FROM pg_proc WHERE proname LIKE 'vitral\\_%' AND proacl IS NOT NULL \
             AND pronamespace = current_schema()::regnamespace",
        )
        .await,
        0
    );
    assert_eq!(problems(pool).await.len(), 13, "every capture function");

    ensure(pool, &on).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());
    assert_eq!(count(pool, "SELECT count(*) FROM schema_state WHERE name = 'ext_capture'").await, 1);
    assert_eq!(installed(pool).await, (5, 13, true));
    // The restore took the hint grant with it: that one is the operator's to give again.
    assert!(!has_privilege(pool, &format!("SELECT has_function_privilege('{}', '{HINT}', 'EXECUTE')", loader.role)).await);
    server.shutdown().await;
}

/// The self-heal is for what an install fixes, on functions this role can replace. A function the
/// schema's owner owns cannot be replaced by an engine role that is not a member of it: the start
/// is refused with the list, as before, and leaves the install alone.
#[tokio::test]
async fn a_restore_without_privileges_is_still_refused_when_the_install_could_not_replace_a_function() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let mut roles = Roles::default();
    let (eng, as_eng) = engine_role(&server, &mut roles).await;
    let boss: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(nspowner)::text FROM pg_namespace WHERE nspname = current_schema()",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_ne!(boss, eng);
    exec(pool, &format!("ALTER FUNCTION {STAGE} OWNER TO \"{boss}\"")).await;
    exec(
        pool,
        "UPDATE pg_proc SET proacl = NULL WHERE proname LIKE 'vitral\\_%' \
         AND pronamespace = current_schema()::regnamespace",
    )
    .await;

    let err = ensure(&as_eng, &cfg("orders")).await.unwrap_err();
    for want in [
        "refusing to start".to_string(),
        "capture triggers stay installed".to_string(),
        format!("PUBLIC can EXECUTE function \"{schema}\".vitral_ext_stage("),
        format!("REVOKE EXECUTE ON FUNCTION \"{schema}\".vitral_ext_stage(jsonb, text[], boolean) FROM PUBLIC"),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    assert_eq!(problems(&as_eng).await.len(), 13, "nothing was changed");
    as_eng.close().await;
    server.shutdown().await;
}

/// The grant on `vitral_ext_hint` is kept when the install replaces the function, and is still
/// accepted. Grants an install does not know of (the staging function to PUBLIC, after a restore
/// without privileges) are closed by the install itself.
#[tokio::test]
async fn the_hint_grant_survives_a_reinstall_and_a_reinstall_closes_the_rest() {
    let server = start("orders").await;
    let pool = server.pool();
    let mut roles = Roles::default();
    let loader = roles.low(&server, "loader", true, false).await;
    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {HINT} TO \"{}\"", loader.role)).await;
    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {STAGE} TO PUBLIC")).await;
    assert_eq!(problems(pool).await.len(), 1);

    ensure(pool, &cfg("orders,notes")).await.unwrap();
    let granted: bool = sqlx::query_scalar(&format!(
        "SELECT has_function_privilege('{}', '{HINT}', 'EXECUTE')",
        loader.role
    ))
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(granted, "the grant on the hint function is still there");
    assert_eq!(problems(pool).await, Vec::<String>::new(), "and the PUBLIC grant is gone");
    server.shutdown().await;
}

/// A capture function that is `SECURITY INVOKER`, or whose `search_path` was changed, is reported
/// with the `ALTER FUNCTION` that sets it right. The install replaces the function with its own
/// settings, so the start runs it in full for that (the fingerprint is the right one, so it would
/// run no DDL otherwise) as it does for a function of this role that `PUBLIC` may execute.
#[tokio::test]
async fn a_function_that_is_not_security_definer_or_lost_its_search_path_is_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    exec(
        pool,
        &format!(
            "ALTER FUNCTION vitral_ext_flush() SECURITY INVOKER; \
             ALTER FUNCTION {STAGE} SET search_path = public"
        ),
    )
    .await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 2, "{found:?}");
    let all = found.join("\n");
    for want in [
        format!("function \"{schema}\".vitral_ext_flush() must be SECURITY DEFINER"),
        "it is SECURITY INVOKER".to_string(),
        format!("function \"{schema}\".vitral_ext_stage(jsonb, text[], boolean) must be SECURITY DEFINER"),
        "search_path = public".to_string(),
        format!("ALTER FUNCTION \"{schema}\".vitral_ext_flush() SECURITY DEFINER SET search_path = pg_catalog, \"{schema}\", pg_temp"),
    ] {
        assert!(all.contains(&want), "missing {want:?} in: {all}");
    }
    // The statement it names works.
    exec(
        pool,
        &format!(
            "ALTER FUNCTION vitral_ext_flush() SECURITY DEFINER SET search_path = pg_catalog, \"{schema}\", pg_temp"
        ),
    )
    .await;
    assert_eq!(problems(pool).await.len(), 1);
    // The start puts the other one right without a statement from the operator.
    ensure(pool, &on).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());

    // So does an install that runs for another reason (a changed allowlist).
    exec(pool, "ALTER FUNCTION vitral_ext_flush() SECURITY INVOKER").await;
    ensure(pool, &cfg("orders,notes")).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());
    server.shutdown().await;
}

/// A role that does not own what the install would replace is told so before the install runs: who
/// owns it and what to run, not Postgres's `must be owner of ...` (SQLSTATE 42501), which the role
/// would get from the same install.
#[tokio::test]
async fn an_install_that_a_foreign_owner_would_deny_says_who_owns_what_before_it_runs() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let mut roles = Roles::default();
    let (eng, as_eng) = engine_role(&server, &mut roles).await;
    let other = format!("ext_other_{schema}");
    exec(
        pool,
        &format!(
            "CREATE ROLE \"{other}\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE; \
             ALTER FUNCTION vitral_tenant_key(text) OWNER TO \"{other}\""
        ),
    )
    .await;
    roles.0.push(other.clone());

    // A changed allowlist, so the install has DDL to run.
    let err = ensure(&as_eng, &cfg("orders,notes"))
        .await
        .unwrap_err();
    for want in [
        "refusing to start".to_string(),
        "nothing was installed or changed".to_string(),
        format!("function \"{schema}\".vitral_tenant_key(text) is owned by \"{other}\""),
        format!("ALTER FUNCTION \"{schema}\".vitral_tenant_key(text) OWNER TO \"{eng}\""),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    assert!(!err.contains("must be owner of"), "{err}");
    // What Postgres itself says to this role.
    let url = std::env::var("DATABASE_URL").unwrap();
    let mut conn = PgConnection::connect_with(
        &vitral::db::options_for(&url, &schema).unwrap().username(&eng).password("np"),
    )
    .await
    .unwrap();
    let denied = sqlx::query("ALTER FUNCTION vitral_tenant_key(text) IMMUTABLE")
        .execute(&mut conn)
        .await
        .unwrap_err();
    assert_eq!(
        denied.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("42501")
    );
    assert!(denied.to_string().contains("must be owner of function vitral_tenant_key"), "{denied}");
    conn.close().await.unwrap();
    as_eng.close().await;
    server.shutdown().await;
}

/// The schema's owner (a superuser, an administrator who restored the database) may own the
/// objects, and the start goes on: it is not a false positive. The engine's role cannot replace
/// them, though, so an install that has to is denied, and the error lists every object it does not
/// own, owners the check accepts included, and says which privilege the schema needs.
#[tokio::test]
async fn an_accepted_owner_the_engine_cannot_act_as_is_named_when_an_install_is_denied() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let mut roles = Roles::default();
    let (eng, as_eng) = engine_role(&server, &mut roles).await;
    let boss: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(nspowner)::text FROM pg_namespace WHERE nspname = current_schema()",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_ne!(boss, eng);
    exec(
        pool,
        &format!(
            "ALTER FUNCTION vitral_tenant_key(text) OWNER TO \"{boss}\"; \
             ALTER TABLE ext_mark OWNER TO \"{boss}\""
        ),
    )
    .await;

    // Accepted: the schema's owner. Its function is closed to PUBLIC, though, so this role cannot
    // even call it: the error says whose it is.
    assert_eq!(problems(&as_eng).await, Vec::<String>::new());
    let err = ensure(&as_eng, &cfg("orders")).await.unwrap_err();
    assert!(
        err.contains("permission denied for function vitral_tenant_key")
            && err.contains(&format!("function \"{schema}\".vitral_tenant_key(text) is owned by \"{boss}\"")),
        "{err}"
    );
    // With the grants an administrator gives it, the start goes on (with a warning).
    exec(
        pool,
        &format!(
            "GRANT EXECUTE ON FUNCTION vitral_tenant_key(text) TO \"{eng}\"; \
             GRANT ALL ON ext_mark TO \"{eng}\""
        ),
    )
    .await;
    ensure(&as_eng, &cfg("orders")).await.unwrap();

    // The error is about who owns what: a grant that has nothing to do with the denial is left out.
    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {STAGE} TO PUBLIC")).await;
    let err = ensure(&as_eng, &cfg("orders,notes"))
        .await
        .unwrap_err();
    assert!(!err.contains("can EXECUTE"), "{err}");
    exec(pool, &format!("REVOKE EXECUTE ON FUNCTION {STAGE} FROM PUBLIC")).await;
    for want in [
        "must be owner of".to_string(),
        "found:".to_string(),
        format!("function \"{schema}\".vitral_tenant_key(text) is owned by \"{boss}\", a role this one (\"{eng}\") is not a member of"),
        format!("ALTER FUNCTION \"{schema}\".vitral_tenant_key(text) OWNER TO \"{eng}\""),
        format!("table \"{schema}\".ext_mark is owned by \"{boss}\""),
        format!("ALTER TABLE \"{schema}\".ext_mark OWNER TO \"{eng}\""),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }

    // Without CREATE on the schema, Postgres says `permission denied for schema`, which is not
    // about ownership.
    exec(
        pool,
        &format!(
            "ALTER FUNCTION vitral_tenant_key(text) OWNER TO \"{eng}\"; ALTER TABLE ext_mark OWNER TO \"{eng}\"; \
             REVOKE CREATE ON SCHEMA \"{schema}\" FROM \"{eng}\""
        ),
    )
    .await;
    let err = ensure(&as_eng, &cfg("orders,notes"))
        .await
        .unwrap_err();
    assert!(
        err.contains("permission denied for schema") && err.contains("needs `USAGE` and `CREATE`"),
        "{err}"
    );
    as_eng.close().await;
    server.shutdown().await;
}

async fn start_off() -> TestServer {
    TestServer::start_ext(&dir(), Config::off()).await.unwrap()
}

/// What the install owns and what it created, counted in the engine's schema.
async fn installed(pool: &PgPool) -> (i64, i64, bool) {
    let triggers = count(
        pool,
        "SELECT count(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         WHERE t.tgname LIKE 'vitral\\_ext\\_%' AND c.relnamespace = current_schema()::regnamespace",
    )
    .await;
    let functions = count(
        pool,
        "SELECT count(*) FROM pg_proc WHERE proname LIKE 'vitral\\_%' \
         AND pronamespace = current_schema()::regnamespace",
    )
    .await;
    let tables: bool = sqlx::query_scalar("SELECT to_regclass('ext_pending') IS NOT NULL")
        .fetch_one(pool)
        .await
        .unwrap();
    (triggers, functions, tables)
}

/// What the install cannot change (an owner it would have to replace, a privilege somebody else
/// holds on `documents`) is found before it runs: the refused start has put no trigger on
/// `documents`, so writers do not pay for a capture that no engine drains.
#[tokio::test]
async fn a_start_refused_for_an_owner_has_installed_nothing() {
    let server = start_off().await;
    let pool = server.pool();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let stranger = roles.low(&server, "stranger", false, false).await;
    assert_eq!(installed(pool).await, (0, 0, false));
    exec(pool, &format!("ALTER TABLE documents OWNER TO \"{}\"", stranger.role)).await;

    let err = ensure(pool, &on).await.unwrap_err();
    assert!(
        err.contains("refusing to start") && err.contains("nothing was installed or changed"),
        "{err}"
    );
    assert!(
        err.contains(&format!("table \"{}\".documents is owned by \"{}\"", server.schema(), stranger.role)),
        "{err}"
    );
    assert_eq!(installed(pool).await, (0, 0, false), "no trigger, function or staging table");

    fix(pool, &problems(pool).await).await;
    ensure(pool, &on).await.unwrap();
    assert_eq!(installed(pool).await, (5, 13, true));
    server.shutdown().await;
}

/// `ALTER DEFAULT PRIVILEGES` grants on every new object. The install removes what it finds on the
/// staging tables, their sequences and the functions it created, so such a role is no cause for a
/// refusal at the first start; what exists already keeps its grants (the hint function's, a monitor's
/// `SELECT` on a staging table).
#[tokio::test]
async fn default_privileges_on_what_the_install_creates_are_removed_and_other_grants_stay() {
    let server = start_off().await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let app = roles.low(&server, "defaults", true, false).await;
    let role = format!("\"{}\"", app.role);
    exec(
        pool,
        &format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA \"{schema}\" GRANT ALL ON TABLES TO {role}; \
             ALTER DEFAULT PRIVILEGES IN SCHEMA \"{schema}\" GRANT ALL ON SEQUENCES TO {role}; \
             ALTER DEFAULT PRIVILEGES IN SCHEMA \"{schema}\" GRANT EXECUTE ON FUNCTIONS TO {role}"
        ),
    )
    .await;

    ensure(pool, &on).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());
    for (what, sql) in [
        ("a staging table", format!("SELECT has_table_privilege('{}', 'ext_pending', 'INSERT')", app.role)),
        ("another", format!("SELECT has_table_privilege('{}', 'ext_mark', 'SELECT')", app.role)),
        ("a sequence", format!("SELECT has_sequence_privilege('{}', 'ext_pending_seq_seq', 'UPDATE')", app.role)),
        ("a function", format!("SELECT has_function_privilege('{}', '{STAGE}', 'EXECUTE')", app.role)),
        ("the hint function", format!("SELECT has_function_privilege('{}', '{HINT}', 'EXECUTE')", app.role)),
    ] {
        assert!(!has_privilege(pool, &sql).await, "{what} kept the default privileges");
    }

    // Grants made on purpose stay when an install replaces the functions.
    exec(
        pool,
        &format!("GRANT SELECT ON ext_pending TO {role}; GRANT EXECUTE ON FUNCTION {HINT} TO {role}"),
    )
    .await;
    ensure(pool, &cfg("orders,notes")).await.unwrap();
    assert!(has_privilege(pool, &format!("SELECT has_table_privilege('{}', 'ext_pending', 'SELECT')", app.role)).await);
    assert!(has_privilege(pool, &format!("SELECT has_function_privilege('{}', '{HINT}', 'EXECUTE')", app.role)).await);
    assert_eq!(problems(pool).await, Vec::<String>::new());
    server.shutdown().await;
}

/// A superuser can do anything, so a grant to one is no grant and, for an engine that is a superuser
/// itself, a superuser may own an object. An engine that is not one refuses an owner it cannot act
/// as, a superuser included.
#[tokio::test]
async fn superusers_are_accepted_as_grantees_and_for_a_superuser_engine_as_owners() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let root = format!("ext_root_{schema}");
    exec(pool, &format!("CREATE ROLE \"{root}\" NOLOGIN SUPERUSER")).await;
    roles.0.push(root.clone());
    let give = format!(
        "GRANT INSERT, TRIGGER ON ext_pending TO \"{root}\"; \
         GRANT EXECUTE ON FUNCTION {STAGE} TO \"{root}\"; \
         ALTER FUNCTION vitral_ext_slim(jsonb) OWNER TO \"{root}\"; \
         ALTER TABLE commits OWNER TO \"{root}\""
    );

    // The test role is a superuser: another superuser's objects and grants are nothing to it.
    exec(pool, &give).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();

    // An engine role that is not a superuser: the grants are still nothing, the owner is a stranger.
    let (_, as_eng) = engine_role(&server, &mut roles).await;
    exec(pool, &give).await;
    let found = problems(&as_eng).await;
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().any(|p| p.contains("vitral_ext_slim") && p.contains(&format!("owned by \"{root}\""))), "{found:?}");
    assert!(found.iter().any(|p| p.contains("commits") && p.contains(&format!("owned by \"{root}\""))), "{found:?}");
    assert!(found.iter().all(|p| !p.contains("EXECUTE") && !p.contains("INSERT")), "{found:?}");
    as_eng.close().await;
    server.shutdown().await;
}

/// A trigger that is not the capture's, on `documents` or a table that inherits from it, runs as
/// whoever writes next: its function must belong to a role this one trusts (or a superuser).
#[tokio::test]
async fn a_trigger_whose_function_belongs_to_a_stranger_is_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let engine = me(pool).await;
    let mut roles = Roles::default();
    let stranger = roles.low(&server, "stranger", false, false).await;
    exec(
        pool,
        "CREATE FUNCTION audit() RETURNS trigger LANGUAGE plpgsql AS $f$ BEGIN RETURN NULL; END $f$; \
         CREATE TRIGGER audit AFTER INSERT ON documents FOR EACH STATEMENT EXECUTE FUNCTION audit()",
    )
    .await;
    // The engine's own audit trigger is fine.
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();

    exec(pool, &format!("ALTER FUNCTION audit() OWNER TO \"{}\"", stranger.role)).await;
    let err = ensure(pool, &on).await.unwrap_err();
    for want in [
        "refusing to start".to_string(),
        format!("trigger \"audit\" on table \"{schema}\".documents runs function \"{schema}\".audit()"),
        format!("owned by \"{}\"", stranger.role),
        format!("DROP TRIGGER \"audit\" ON \"{schema}\".documents"),
        format!("ALTER FUNCTION \"{schema}\".audit() OWNER TO \"{engine}\""),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "the capture's own triggers are not reported: {found:?}");
    fix(pool, &found).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());

    // A table that inherits from `documents` has its own owner and its own triggers.
    exec(
        pool,
        &format!(
            "CREATE TABLE documents_part () INHERITS (documents); \
             ALTER TABLE documents_part OWNER TO \"{r}\"",
            r = stranger.role
        ),
    )
    .await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains(&format!("table \"{schema}\".documents_part is owned by \"{}\"", stranger.role)),
        "{found:?}"
    );
    fix(pool, &found).await;
    exec(pool, &format!("GRANT TRIGGER ON documents_part TO \"{}\"", stranger.role)).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains(&format!("\"{}\" has TRIGGER on table \"{schema}\".documents_part", stranger.role)), "{found:?}");
    fix(pool, &found).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    exec(pool, "DROP TABLE documents_part").await;
    server.shutdown().await;
}

/// `REFERENCES` on a staging table lets a foreign key point at it, and the flush's deletes then fail.
#[tokio::test]
async fn references_on_a_staging_table_is_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let mut roles = Roles::default();
    let fk = roles.low(&server, "fk", true, false).await;
    exec(pool, &format!("GRANT REFERENCES ON ext_pending TO \"{}\"", fk.role)).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("has REFERENCES on table"), "{found:?}");
    fix(pool, &found).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    server.shutdown().await;
}

/// `schema_state` holds the install fingerprint: a role that can delete the row makes every process
/// reinstall and announce a change, and `TRIGGER` on it runs code as the engine. A default
/// `GRANT ALL ON TABLES` hands out both, so it is closed like `commits`, and its owner is looked at.
#[tokio::test]
async fn the_table_of_the_install_fingerprint_is_closed_and_owned_like_commits() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = cfg("orders");
    let mut roles = Roles::default();
    let writer = roles.low(&server, "writer", true, true).await;
    let w = format!("\"{}\"", writer.role);
    assert_eq!(problems(pool).await, Vec::<String>::new());

    // Reading it is nobody's business.
    exec(pool, &format!("GRANT SELECT ON schema_state TO {w}")).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    exec(pool, &format!("GRANT ALL ON schema_state TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    assert!(
        err.contains(&format!("{w} has INSERT, UPDATE, DELETE, TRUNCATE, TRIGGER"))
            && err.contains(&format!("on table \"{schema}\".schema_state"))
            && err.contains("nothing was installed or changed"),
        "{err}"
    );
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    fix(pool, &found).await;
    for privilege in ["INSERT", "UPDATE", "DELETE", "TRUNCATE", "TRIGGER"] {
        assert!(
            !has_privilege(pool, &format!("SELECT has_table_privilege('{}', 'schema_state', '{privilege}')", writer.role))
                .await,
            "{privilege}"
        );
    }
    assert!(has_privilege(pool, &format!("SELECT has_table_privilege('{}', 'schema_state', 'SELECT')", writer.role)).await);
    // A grant on single columns is a write too.
    exec(pool, &format!("GRANT UPDATE (hash) ON schema_state TO {w}")).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains(&format!("{w} has UPDATE (\"hash\") on table \"{schema}\".schema_state")), "{found:?}");
    fix(pool, &found).await;

    // Another owner could write it, and add a trigger to it.
    exec(pool, &format!("ALTER TABLE schema_state OWNER TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    assert!(
        err.contains(&format!("table \"{schema}\".schema_state is owned by {w}"))
            && err.contains(&format!("ALTER TABLE \"{schema}\".schema_state OWNER TO")),
        "{err}"
    );
    fix(pool, &problems(pool).await).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();
    server.shutdown().await;
}

/// A role this one is a member of may own an object only when it cannot log in: anybody who logs in
/// as it can replace what it owns. The docs reason about its members; the role itself counts too.
#[tokio::test]
async fn a_role_the_engine_belongs_to_that_can_log_in_may_not_own_an_object() {
    let server = start("orders").await;
    let pool = server.pool();
    let engine = me(pool).await;
    let mut roles = Roles::default();
    let group = roles.low(&server, "group", false, false).await;
    let g = format!("\"{}\"", group.role);
    exec(pool, &format!("GRANT {g} TO \"{engine}\"; ALTER FUNCTION {HINT} OWNER TO {g}")).await;
    assert_eq!(problems(pool).await, Vec::<String>::new(), "a group nobody logs in as");

    exec(pool, &format!("ALTER ROLE {g} LOGIN")).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("vitral_ext_hint") && found[0].contains(&format!("owned by {g}")),
        "{found:?}"
    );
    exec(pool, &format!("ALTER ROLE {g} NOLOGIN")).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    exec(pool, &format!("ALTER FUNCTION {HINT} OWNER TO \"{engine}\"")).await;
    server.shutdown().await;
}

/// On PostgreSQL 16+ a membership counts only if it lets the role use the other one. An ADMIN-only
/// row (what a `CREATEROLE` role gets for every role it creates) does not: the role it administers
/// is a stranger, not a group this role can act as.
#[tokio::test]
async fn an_admin_only_membership_does_not_make_a_role_an_acceptable_owner() {
    let server = start("orders").await;
    let pool = server.pool();
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(pool)
        .await
        .unwrap();
    if version < 160_000 {
        eprintln!("skipped: PostgreSQL {version} has no INHERIT or SET option on a membership");
        server.shutdown().await;
        return;
    }
    let engine = me(pool).await;
    let mut roles = Roles::default();
    let group = roles.low(&server, "writers", false, false).await;
    let g = format!("\"{}\"", group.role);
    exec(pool, &format!("ALTER FUNCTION {HINT} OWNER TO {g}")).await;

    // The role the engine created, which it administers and cannot use.
    exec(pool, &format!("GRANT {g} TO \"{engine}\" WITH ADMIN TRUE, INHERIT FALSE, SET FALSE")).await;
    let found = problems(pool).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("vitral_ext_hint") && found[0].contains(&format!("owned by {g}")),
        "{found:?}"
    );

    // Any option that lets it use the role does.
    for options in ["ADMIN FALSE, INHERIT TRUE, SET FALSE", "ADMIN FALSE, INHERIT FALSE, SET TRUE"] {
        exec(pool, &format!("REVOKE {g} FROM \"{engine}\"; GRANT {g} TO \"{engine}\" WITH {options}")).await;
        assert_eq!(problems(pool).await, Vec::<String>::new(), "{options}");
    }
    exec(pool, &format!("ALTER FUNCTION {HINT} OWNER TO \"{engine}\"")).await;
    server.shutdown().await;
}
