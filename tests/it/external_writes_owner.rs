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

use super::external_writes::{Low, count, start};

const STAGE: &str = "vitral_ext_stage(jsonb, text[], boolean, text)";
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
    let on = Config::parse("orders").unwrap();
    ensure(pool, &on).await.unwrap();
    // A reinstall (another allowlist) leaves it healthy too.
    ensure(pool, &Config::parse("orders,notes").unwrap()).await.unwrap();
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
    ensure(&as_eng, &Config::parse("orders").unwrap()).await.unwrap();
    ensure(&as_eng, &Config::parse("orders,notes").unwrap()).await.unwrap();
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
    let on = Config::parse("orders").unwrap();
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
    assert!(err.starts_with("external writes:") && err.contains("refusing to enable"), "{err}");
    for want in [
        format!("function \"{schema}\".vitral_ext_stage(") + "jsonb, text[], boolean, text) is owned by",
        format!("table \"{schema}\".ext_pending is owned by \"{}\"", stranger.role),
        format!("table \"{schema}\".documents is owned by \"{}\"", stranger.role),
        format!("table \"{schema}\".commits is owned by \"{}\"", stranger.role),
        format!("ALTER FUNCTION \"{schema}\".vitral_ext_stage(jsonb, text[], boolean, text) OWNER TO \"{engine}\""),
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
    ensure(&as_eng, &Config::parse("orders").unwrap()).await.unwrap();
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
    let on = Config::parse("orders").unwrap();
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
    let err = ensure(pool, &on).await.unwrap_err();
    for want in [
        format!("PUBLIC can EXECUTE function \"{schema}\".vitral_ext_stage("),
        format!("REVOKE EXECUTE ON FUNCTION \"{schema}\".vitral_ext_stage(jsonb, text[], boolean, text) FROM PUBLIC"),
        format!("{role} can EXECUTE function \"{schema}\".vitral_ext_flush()"),
        format!("{role} has INSERT, UPDATE on table \"{schema}\".ext_pending"),
        format!("REVOKE INSERT, UPDATE ON TABLE \"{schema}\".ext_pending FROM {role}"),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    assert_eq!(problems(pool).await.len(), 3);

    // PUBLIC on the hint function is not the operator's grant to a role.
    exec(pool, &format!("GRANT EXECUTE ON FUNCTION {HINT} TO PUBLIC")).await;
    assert_eq!(problems(pool).await.len(), 4);

    exec(
        pool,
        &format!(
            "REVOKE EXECUTE ON FUNCTION {STAGE} FROM PUBLIC; REVOKE EXECUTE ON FUNCTION {HINT} FROM PUBLIC; \
             REVOKE INSERT, UPDATE ON ext_pending FROM {role}; \
             REVOKE EXECUTE ON FUNCTION vitral_ext_flush() FROM {role}"
        ),
    )
    .await;
    ensure(pool, &on).await.unwrap();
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
    let on = Config::parse("orders").unwrap();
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
    let on = Config::parse("orders").unwrap();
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
/// number from them). `USAGE` on a sequence changes nothing.
#[tokio::test]
async fn trigger_on_documents_writes_on_commits_and_update_on_sequences_are_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = Config::parse("orders").unwrap();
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
    assert_eq!(found.len(), 1, "USAGE on the sequences is not reported: {found:?}");
    assert!(found[0].contains(&format!("{w} has INSERT, TRIGGER on table \"{schema}\".commits")), "{found:?}");

    exec(pool, &format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA \"{schema}\" TO {w}")).await;
    let err = ensure(pool, &on).await.unwrap_err();
    assert!(
        err.contains(&format!("{w} has UPDATE on sequence \"{schema}\".ext_pending_seq_seq"))
            && err.contains(&format!("REVOKE UPDATE ON SEQUENCE \"{schema}\".ext_pending_seq_seq FROM {w}")),
        "{err}"
    );
    let found = problems(pool).await;
    // `ext_pending`'s, and the two of `commits`.
    assert_eq!(found.len(), 4, "{found:?}");
    fix(pool, &found).await;
    assert_eq!(problems(pool).await, Vec::<String>::new());
    ensure(pool, &on).await.unwrap();
    server.shutdown().await;
}

/// After a restore with `--no-privileges` every function has no ACL at all (`proacl` is NULL), which
/// is `EXECUTE` for PUBLIC: the start is refused, and the documented way out (remove the
/// fingerprint, so that the install runs in full) puts the revokes back.
#[tokio::test]
async fn a_restore_without_privileges_is_refused_until_the_fingerprint_is_removed() {
    let server = start("orders").await;
    let pool = server.pool();
    let on = Config::parse("orders").unwrap();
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

    let err = ensure(pool, &on).await.unwrap_err();
    assert!(err.contains("refusing to enable") && err.contains("PUBLIC can EXECUTE function"), "{err}");
    assert_eq!(problems(pool).await.len(), 12, "every capture function");

    exec(pool, "DELETE FROM schema_state WHERE name = 'ext_capture'").await;
    ensure(pool, &on).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());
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

    ensure(pool, &Config::parse("orders,notes").unwrap()).await.unwrap();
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
/// with the `ALTER FUNCTION` that sets it right. An install that runs (a changed allowlist) does
/// that itself.
#[tokio::test]
async fn a_function_that_is_not_security_definer_or_lost_its_search_path_is_reported() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = server.schema().to_string();
    let on = Config::parse("orders").unwrap();
    exec(
        pool,
        &format!(
            "ALTER FUNCTION vitral_ext_flush() SECURITY INVOKER; \
             ALTER FUNCTION {STAGE} SET search_path = public"
        ),
    )
    .await;
    let err = ensure(pool, &on).await.unwrap_err();
    for want in [
        format!("function \"{schema}\".vitral_ext_flush() must be SECURITY DEFINER"),
        "it is SECURITY INVOKER".to_string(),
        format!("function \"{schema}\".vitral_ext_stage(jsonb, text[], boolean, text) must be SECURITY DEFINER"),
        "search_path = public".to_string(),
        format!("ALTER FUNCTION \"{schema}\".vitral_ext_flush() SECURITY DEFINER SET search_path = pg_catalog, \"{schema}\", pg_temp"),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
    assert_eq!(problems(pool).await.len(), 2);
    // The statement it names works.
    exec(
        pool,
        &format!(
            "ALTER FUNCTION vitral_ext_flush() SECURITY DEFINER SET search_path = pg_catalog, \"{schema}\", pg_temp"
        ),
    )
    .await;
    assert_eq!(problems(pool).await.len(), 1);
    // And so does an install that runs: it replaces the function with its own settings.
    ensure(pool, &Config::parse("orders,notes").unwrap()).await.unwrap();
    assert_eq!(problems(pool).await, Vec::<String>::new());
    server.shutdown().await;
}

/// A role that does not own what the install replaces gets Postgres's `must be owner of ...`
/// (SQLSTATE 42501); the start-up error also says who owns it and what to run.
#[tokio::test]
async fn an_install_denied_by_a_foreign_owner_says_who_owns_what() {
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
    let err = ensure(&as_eng, &Config::parse("orders,notes").unwrap())
        .await
        .unwrap_err();
    for want in [
        "must be owner of function vitral_tenant_key".to_string(),
        format!("function \"{schema}\".vitral_tenant_key(text) is owned by \"{other}\""),
        format!("ALTER FUNCTION \"{schema}\".vitral_tenant_key(text) OWNER TO \"{eng}\""),
    ] {
        assert!(err.contains(&want), "missing {want:?} in: {err}");
    }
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
    let err = ensure(&as_eng, &Config::parse("orders").unwrap()).await.unwrap_err();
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
    ensure(&as_eng, &Config::parse("orders").unwrap()).await.unwrap();

    let err = ensure(&as_eng, &Config::parse("orders,notes").unwrap())
        .await
        .unwrap_err();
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
    let err = ensure(&as_eng, &Config::parse("orders,notes").unwrap())
        .await
        .unwrap_err();
    assert!(
        err.contains("permission denied for schema") && err.contains("needs `USAGE` and `CREATE`"),
        "{err}"
    );
    as_eng.close().await;
    server.shutdown().await;
}
