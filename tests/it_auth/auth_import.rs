//! User import: v1 format, reasons, idempotency, dry-run, lock, CLI and HTTP.
//! Each test opens its own schema. Never prints passwords, hashes or secrets.

use crate::support;

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::{Value, json};
use support::*;
use vitral::auth_config::AuthAdminConfig;
use vitral::auth_import::{self, Actor, ImportErr, Mode, Report};
use vitral::harness::TestServer;

const HEADER: &str = r#"{"format":"vitral-auth-import","version":1}"#;
const TOTP_SECRET: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";

fn master() -> [u8; 32] {
    vitral::envvars::parse_key(TEST_MASTER_KEY).unwrap()
}

fn vector(name: &str) -> (String, String) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth_import/better_auth_scrypt.json");
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let found = fixture["vectors"].as_array().unwrap().iter().find(|item| item["name"] == name).unwrap();
    (found["password"].as_str().unwrap().into(), found["hash"].as_str().unwrap().into())
}

fn file(records: &[Value]) -> Vec<u8> {
    let mut out = String::from(HEADER);
    out.push('\n');
    for record in records {
        out.push_str(&record.to_string());
        out.push('\n');
    }
    out.into_bytes()
}

async fn run(server: &TestServer, bytes: &[u8], dry_run: bool) -> Result<Report, ImportErr> {
    auth_import::run(server.pool(), Some(master()), bytes, Mode { dry_run }, &Actor::cli()).await
}

/// Fingerprint of every `auth_*` table (excluding the audit) plus the audit's count, max id and sequence.
async fn fingerprint(pool: &sqlx::PgPool) -> Vec<String> {
    let mut out = Vec::new();
    for table in [
        "auth_users",
        "auth_passwords",
        "auth_verified_emails",
        "auth_accounts",
        "auth_totp",
        "auth_backup_codes",
        "auth_sessions",
        "auth_refresh_tokens",
        "auth_challenges",
        "auth_mfa_challenges",
        "auth_passkeys",
        "auth_oauth_requests",
    ] {
        let hash: String = sqlx::query_scalar(&format!(
            "SELECT md5(coalesce(string_agg(t::text, '|' ORDER BY t::text), '')) FROM {table} t"
        ))
        .fetch_one(pool)
        .await
        .unwrap();
        out.push(format!("{table}={hash}"));
    }
    out.push(audit_state(pool).await);
    out
}

async fn audit_state(pool: &sqlx::PgPool) -> String {
    let (n, max): (i64, Option<i64>) = sqlx::query_as("SELECT count(*), max(id) FROM auth_audit")
        .fetch_one(pool)
        .await
        .unwrap();
    let (last, called): (i64, bool) = sqlx::query_as("SELECT last_value, is_called FROM auth_audit_id_seq")
        .fetch_one(pool)
        .await
        .unwrap();
    format!("audit={n}/{max:?}/{last}/{called}")
}

fn comparable(report: &Report) -> Value {
    let mut value = serde_json::to_value(report).unwrap();
    let map = value.as_object_mut().unwrap();
    map.remove("dryRun");
    map.remove("elapsedMs");
    value
}

fn reasons(report: &Report) -> BTreeSet<String> {
    report.problems.iter().map(|item| item.reason.clone()).collect()
}

async fn seed_existing(server: &TestServer) {
    let pool = server.pool();
    for sql in [
        "INSERT INTO auth_verified_emails (email, user_id) VALUES ('taken@x.test', 'usr_owner')",
        "INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ('github', '999', 'usr_owner')",
        "INSERT INTO auth_verified_emails (email, user_id) VALUES ('ex@x.test', 'usr_exists')",
        "INSERT INTO auth_verified_emails (email, user_id) VALUES ('same@x.test', 'usr_same')",
        "INSERT INTO auth_passwords (user_id, phc) VALUES ('usr_same', 'x')",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
}

/// One valid record per factor, plus the ones that collide with [`seed_existing`].
async fn main_records() -> Vec<Value> {
    let (_, ba_hash) = vector("ascii");
    let phc = vitral::auth_password::hash_password(PASSWORD).await.unwrap();
    vec![
        json!({"userId": "usr_ba", "verifiedEmails": ["BA@x.test"], "password": {"format": "better-auth-scrypt", "hash": ba_hash}}),
        json!({"userId": "usr_gh", "verifiedEmails": ["gh@x.test"], "accounts": [{"provider": "github", "providerAccountId": "583231"}]}),
        json!({"userId": "usr_totp", "verifiedEmails": ["totp@x.test"], "password": {"format": "phc", "hash": phc},
               "totp": {"secretBase32": TOTP_SECRET, "digits": 6, "period": 30, "algorithm": "SHA1"}}),
        json!({"userId": "usr_dis", "verifiedEmails": ["dis@x.test"], "password": {"format": "phc", "hash": phc}, "disabled": true}),
        json!({"userId": "usr_go", "accounts": [{"provider": "google", "providerAccountId": "1083"},
                                                {"provider": "claude", "providerAccountId": "Pairwise-Sub_1"}]}),
        json!({"userId": "usr_c1", "verifiedEmails": ["taken@x.test"]}),
        json!({"userId": "usr_c2", "accounts": [{"provider": "github", "providerAccountId": "999"}]}),
        json!({"userId": "usr_exists", "verifiedEmails": ["ex@x.test", "new@x.test"]}),
        json!({"userId": "usr_same", "verifiedEmails": ["same@x.test"], "password": {"format": "phc", "hash": phc}}),
    ]
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn import_creates_and_is_idempotent() {
    let github = GithubMock::start(583231, "gh@x.test").await;
    let (_scene, server) = start_native_with(github.settings()).await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_existing(&server).await;
    let bytes = file(&main_records().await);

    // Dry-run over state S: same report as the live run, and nothing written.
    let before = fingerprint(pool).await;
    let dry = run(&server, &bytes, true).await.unwrap();
    assert!(dry.dry_run);
    assert_eq!(fingerprint(pool).await, before, "the dry-run wrote something");
    let live = run(&server, &bytes, false).await.unwrap();
    assert!(!live.dry_run);
    assert_eq!(comparable(&dry), comparable(&live), "dry-run and live run do not match");
    assert_eq!(live.totals.records, 9);
    assert_eq!(live.totals.created, 5);
    assert_eq!(live.totals.unchanged, 1);
    assert_eq!(live.totals.conflict, 3);
    assert_eq!(live.totals.invalid, 0);
    assert_eq!(live.exit_code(), 3);
    assert_eq!(live.factors.password, 3);
    assert_eq!(live.factors.password_scrypt, 1);
    assert_eq!(live.factors.verified_email, 4);
    assert_eq!(live.factors.github, 1);
    assert_eq!(live.factors.google, 1);
    assert_eq!(live.factors.claude, 1);
    assert_eq!(live.factors.totp, 1);
    assert_eq!(live.factors.disabled, 1);
    let conflicts: Vec<(u64, Option<&str>, &str)> = live
        .problems
        .iter()
        .map(|item| (item.line, item.user_id.as_deref(), item.reason.as_str()))
        .collect();
    assert_eq!(
        conflicts,
        [
            (7, Some("usr_c1"), "email_taken"),
            (8, Some("usr_c2"), "account_taken"),
            (9, Some("usr_exists"), "user_exists_differs")
        ]
    );
    // Nothing was overwritten.
    let owner: String = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = 'taken@x.test'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(owner, "usr_owner");
    assert_eq!(count(pool, "SELECT count(*) FROM auth_verified_emails WHERE email = 'new@x.test'").await, 0);
    let same: String = sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = 'usr_same'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(same, "x", "unchanged does not rewrite the hash");
    assert_eq!(count(pool, "SELECT count(*) FROM auth_users WHERE imported_at IS NOT NULL").await, 5);
    // The TOTP secret is stored encrypted, not in plaintext.
    let stored: Vec<u8> = sqlx::query_scalar("SELECT secret_ciphertext FROM auth_totp WHERE user_id = 'usr_totp'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains("JBSWY3DP"));
    // One `import` audit per live run, none for the dry-run.
    let imports: Vec<sqlx::types::Json<Value>> =
        sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'import' ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(imports.len(), 1);
    assert_eq!(
        imports[0].0,
        json!({"actor": "cli", "via": "cli", "created": 5, "unchanged": 1, "conflict": 3, "invalid": 0})
    );

    // Second run: everything created comes back `unchanged` and the tables do not change.
    let snapshot = fingerprint(pool).await;
    let second = run(&server, &bytes, false).await.unwrap();
    assert_eq!(second.totals.created, 0);
    assert_eq!(second.totals.unchanged, 6);
    assert_eq!(second.totals.conflict, 3);
    let after = fingerprint(pool).await;
    assert_eq!(after[..after.len() - 1], snapshot[..snapshot.len() - 1], "the second run changed tables");
    assert_eq!(count(pool, "SELECT count(*) FROM auth_audit WHERE event = 'import'").await, 2);

    // The created users can sign in.
    let (ba_password, _) = vector("ascii");
    let ba = sign_in(&base, "ba@x.test", &ba_password).await;
    assert_eq!(ba.status, 200, "{}", ba.text);
    let rehashed: String = sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = 'usr_ba'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(rehashed.starts_with("$argon2id$"));
    // After the rehash, another run still reports `unchanged`: the hash is not compared.
    let third = run(&server, &bytes, true).await.unwrap();
    assert_eq!(third.totals.unchanged, 6);

    let gh = github_sign_in(&base).await;
    assert_eq!(gh.status, 200, "{}", gh.text);
    let access = gh.body["accessToken"].as_str().unwrap().to_string();
    let who = send("POST", &format!("{base}/api/query"), Some(&access), Some(br#"{"path":"whoami"}"#.to_vec()), &[]).await;
    assert_eq!(who.body["value"]["subject"], "usr_gh", "{}", who.text);
    assert_eq!(count(pool, "SELECT count(*) FROM documents WHERE table_name = 'people'").await, 0, "no createUser");

    let first = sign_in(&base, "totp@x.test", PASSWORD).await;
    assert_eq!(first.status, 200, "{}", first.text);
    assert_eq!(first.body["mfaRequired"], true);
    let code = vitral::auth_totp::code_for_step_b32(TOTP_SECRET, now_step()).unwrap();
    let verified = send(
        "POST",
        &format!("{base}/auth/totp/verify"),
        None,
        Some(
            json!({"id": first.body["id"], "mfaToken": first.body["mfaToken"], "code": code})
                .to_string()
                .into_bytes(),
        ),
        &[],
    )
    .await;
    assert_eq!(verified.status, 200, "{}", verified.text);
    assert!(verified.body["accessToken"].is_string());

    let disabled = sign_in(&base, "dis@x.test", PASSWORD).await;
    assert_eq!(disabled.status, 401, "{}", disabled.text);
    server.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn each_reason_and_format() {
    let (_scene, server) = start_native().await;
    seed_existing(&server).await;
    for bad in [
        &b""[..],
        b"\n",
        br#"{"format":"vitral-auth-import","version":2}"#,
        br#"{"format":"other","version":1}"#,
        br#"{"userId":"u1","verifiedEmails":["a@x.test"]}"#,
    ] {
        assert_eq!(run(&server, bad, true).await.unwrap_err(), ImportErr::UnsupportedFormat);
    }
    let mut many = String::from(HEADER);
    for n in 0..=auth_import::MAX_RECORDS {
        many.push_str(&format!("\n{{\"userId\":\"u{n}\"}}"));
    }
    assert_eq!(run(&server, many.as_bytes(), true).await.unwrap_err(), ImportErr::TooManyRecords);

    let (_, ba_hash) = vector("ascii");
    let lines: Vec<String> = vec![
        "this is not json".into(),
        json!({"userId": "r_unknown", "verifiedEmails": ["r1@x.test"], "nickname": "x"}).to_string(),
        json!({"userId": "has space", "verifiedEmails": ["r2@x.test"]}).to_string(),
        json!({"userId": "r_email", "verifiedEmails": ["not-an-email"]}).to_string(),
        json!({"userId": "r_hash", "verifiedEmails": ["r3@x.test"], "password": {"format": "phc", "hash": "nothing"}}).to_string(),
        json!({"userId": "r_cap", "verifiedEmails": ["r4@x.test"], "password": {"format": "phc", "hash": "$scrypt$ln=15,r=16,p=1$c29tZXNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaA"}}).to_string(),
        json!({"userId": "r_prov", "accounts": [{"provider": "apple", "providerAccountId": "1"}]}).to_string(),
        json!({"userId": "r_acc", "accounts": [{"provider": "github", "providerAccountId": "abc"}]}).to_string(),
        json!({"userId": "r_totp", "verifiedEmails": ["r5@x.test"], "totp": {"secretBase32": TOTP_SECRET, "digits": 8}}).to_string(),
        json!({"userId": "r_secret", "verifiedEmails": ["r6@x.test"], "totp": {"secretBase32": "JBSW"}}).to_string(),
        json!({"userId": "r_pw", "password": {"format": "better-auth-scrypt", "hash": ba_hash}}).to_string(),
        json!({"userId": "r_none"}).to_string(),
        json!({"userId": "r_dup", "verifiedEmails": ["r7@x.test"]}).to_string(),
        json!({"userId": "r_dup", "verifiedEmails": ["r8@x.test"]}).to_string(),
        json!({"userId": "r_dup2", "verifiedEmails": ["R7@x.test"]}).to_string(),
        json!({"userId": "r_taken", "verifiedEmails": ["taken@x.test"]}).to_string(),
        json!({"userId": "r_linked", "accounts": [{"provider": "github", "providerAccountId": "999"}]}).to_string(),
        json!({"userId": "usr_exists", "verifiedEmails": ["other@x.test"]}).to_string(),
        format!("{{\"userId\":\"r_long\",\"verifiedEmails\":[\"r9@x.test\"],\"x\":\"{}\"}}", "a".repeat(auth_import::MAX_LINE_BYTES)),
    ];
    let mut text = format!("{HEADER}\n");
    for line in &lines {
        text.push_str(line);
        text.push('\n');
    }
    let report = run(&server, text.as_bytes(), false).await.unwrap();
    let mut want: BTreeSet<String> = auth_import::REASONS.iter().map(|item| item.to_string()).collect();
    want.remove("master_key_missing");
    assert_eq!(reasons(&report), want, "{:?}", report.problems);
    assert_eq!(report.totals.created, 1, "only r_dup");
    assert_eq!(report.exit_code(), 3);
    let first_dup = report.problems.iter().find(|item| item.reason == "duplicate_in_file").unwrap();
    assert_eq!(first_dup.line, 15, "the second r_dup, not the first");
    // `userId` only when it was read and is valid.
    let bad_user = report.problems.iter().find(|item| item.reason == "bad_user_id").unwrap();
    assert!(bad_user.user_id.is_none());
    let unknown = report.problems.iter().find(|item| item.reason == "unknown_field").unwrap();
    assert_eq!(unknown.user_id.as_deref(), Some("r_unknown"));
    // The report carries neither the line nor the hash.
    let dump = serde_json::to_string(&report).unwrap();
    for secret in ["this is not json", "nickname", "aGFzaGhh", &ba_hash, "taken@x.test", "r7@x.test", TOTP_SECRET] {
        assert!(!dump.contains(secret), "the report contains {secret}");
    }

    // Without the master key, a record with TOTP is invalid and the rest continue.
    let totp = file(&[
        json!({"userId": "r_mk", "verifiedEmails": ["mk@x.test"], "totp": {"secretBase32": TOTP_SECRET}}),
        json!({"userId": "r_ok", "verifiedEmails": ["ok@x.test"]}),
    ]);
    let without = auth_import::run(server.pool(), None, &totp, Mode { dry_run: true }, &Actor::cli()).await.unwrap();
    assert_eq!(reasons(&without), BTreeSet::from(["master_key_missing".to_string()]));
    assert_eq!(without.totals.created, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn abort_lock_and_exit_codes() {
    let (_scene, server) = start_native().await;
    let pool = server.pool();
    let clean = file(&[json!({"userId": "usr_1", "verifiedEmails": ["one@x.test"]})]);
    let report = run(&server, &clean, false).await.unwrap();
    assert_eq!(report.exit_code(), 0);
    assert_eq!(report.totals.created, 1);

    // Another import holds the lock: the second one does not run.
    let mut holder = pool.acquire().await.unwrap();
    let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(7243009, hashtext(current_schema()))")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    assert!(held);
    let before = audit_state(pool).await;
    assert_eq!(run(&server, &clean, false).await.unwrap_err(), ImportErr::Running);
    assert_eq!(audit_state(pool).await, before);
    sqlx::query("SELECT pg_advisory_unlock(7243009, hashtext(current_schema()))")
        .execute(&mut *holder)
        .await
        .unwrap();
    drop(holder);

    // The database fails midway: committed work stays, and the report says where it stopped.
    sqlx::query(
        "CREATE FUNCTION test_failure() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'test failure' USING ERRCODE = 'XX000'; END $$",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER test_failure BEFORE INSERT ON auth_users FOR EACH ROW \
         WHEN (NEW.user_id = 'usr_boom') EXECUTE FUNCTION test_failure()",
    )
    .execute(pool)
    .await
    .unwrap();
    let cut = file(&[
        json!({"userId": "usr_2", "verifiedEmails": ["two@x.test"]}),
        json!({"userId": "usr_boom", "verifiedEmails": ["boom@x.test"]}),
        json!({"userId": "usr_3", "verifiedEmails": ["three@x.test"]}),
    ]);
    let aborted = run(&server, &cut, false).await.unwrap();
    assert!(aborted.aborted);
    assert_eq!(aborted.last_line, Some(3));
    assert_eq!(aborted.totals.created, 1);
    assert_eq!(aborted.exit_code(), 1);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_users WHERE user_id IN ('usr_2', 'usr_boom', 'usr_3')").await, 1);
    let meta: sqlx::types::Json<Value> =
        sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'import' ORDER BY id DESC LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(meta.0["aborted"], true);
    sqlx::query("DROP TRIGGER test_failure ON auth_users").execute(pool).await.unwrap();
    // Running again resumes: committed records come back `unchanged`.
    let resumed = run(&server, &cut, false).await.unwrap();
    assert_eq!((resumed.totals.unchanged, resumed.totals.created), (1, 2));
    assert_eq!(resumed.exit_code(), 0);
    server.shutdown().await;

    // The CLI: a missing file exits with 1 without touching the database.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_vitral"))
        .args(["auth", "import", "/nonexistent/vitral-auth-import.jsonl", "--dry-run"])
        .env_remove("DATABASE_URL")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let usage = std::process::Command::new(env!("CARGO_BIN_EXE_vitral"))
        .args(["auth", "import"])
        .output()
        .unwrap();
    assert_eq!(usage.status.code(), Some(1));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn import_over_http() {
    let body = file(&[json!({"userId": "usr_h", "verifiedEmails": ["h@x.test"]})]);

    // The switch is read at startup: one engine without it and another with it.
    let (_scene, closed) = start_native().await;
    let (_, closed_key) = admin_key(&closed, "auth-console", "auth:admin").await;
    let url = format!("{}/admin/auth/import?dryRun=true", http_base(&closed));
    let off = send("POST", &url, Some(&closed_key), Some(body.clone()), &[]).await;
    assert_eq!(off.status, 403, "{}", off.text);
    assert_eq!(off.code(), "import_disabled");
    closed.shutdown().await;

    let (_scene, server) = start_native_with(AuthAdminConfig {
        auth_import: true,
        ..settings()
    })
    .await;
    let base = http_base(&server);
    let pool = server.pool();
    let (key_id, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    let (_, write_key) = admin_key(&server, "editor", "data:write").await;
    let url = |query: &str| format!("{base}/admin/auth/import{query}");
    let send_import = |query: String, token: String, body: Vec<u8>| async move {
        send("POST", &query, Some(&token), Some(body), &[]).await
    };

    let scope = send_import(url("?dryRun=true"), write_key.clone(), body.clone()).await;
    assert_eq!(scope.status, 403);
    assert_eq!(scope.code(), "insufficient_scope");
    for query in ["", "?dryRun=", "?dryRun=yes", "?dryRun=true&dryRun=false", "?dryRun=true&x=1"] {
        let reply = send_import(url(query), auth_key.clone(), body.clone()).await;
        assert_eq!(reply.status, 400, "{query}: {}", reply.text);
    }
    let mut huge = body.clone();
    huge.resize(vitral::auth_admin::MAX_IMPORT_BODY + 1, b'\n');
    let big = send_import(url("?dryRun=true"), auth_key.clone(), huge).await;
    assert_eq!(big.status, 413, "{}", big.text);
    {
        let _slot = vitral::auth_admin::test_hold_import_slot(&server.engine).unwrap();
        let busy = send_import(url("?dryRun=true"), auth_key.clone(), body.clone()).await;
        assert_eq!(busy.status, 429, "{}", busy.text);
        assert_eq!(busy.code(), "busy");
    }
    let format = send_import(url("?dryRun=true"), auth_key.clone(), b"{}\n".to_vec()).await;
    assert_eq!(format.status, 400);
    assert_eq!(format.code(), "unsupported_format");

    let mut holder = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(7243009, hashtext(current_schema()))")
        .execute(&mut *holder)
        .await
        .unwrap();
    let locked = send_import(url("?dryRun=false"), auth_key.clone(), body.clone()).await;
    assert_eq!(locked.status, 409, "{}", locked.text);
    assert_eq!(locked.code(), "import_running");
    sqlx::query("SELECT pg_advisory_unlock(7243009, hashtext(current_schema()))")
        .execute(&mut *holder)
        .await
        .unwrap();
    drop(holder);

    let before = audit_state(pool).await;
    let dry = send_import(url("?dryRun=true"), auth_key.clone(), body.clone()).await;
    assert_eq!(dry.status, 200, "{}", dry.text);
    assert_eq!(dry.body["dryRun"], true);
    assert_eq!(dry.body["totals"]["created"], 1);
    assert_eq!(dry.header("cache-control").as_deref(), Some("no-store"));
    assert_eq!(audit_state(pool).await, before, "the dry-run does not write an audit");
    let live = send_import(url("?dryRun=false"), auth_key.clone(), body.clone()).await;
    assert_eq!(live.status, 200, "{}", live.text);
    assert_eq!(live.body["totals"]["created"], 1);
    let meta: sqlx::types::Json<Value> =
        sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'import' ORDER BY id DESC LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(meta.0["via"], "http");
    assert_eq!(meta.0["actor"], "vak");
    assert_eq!(meta.0["key_id"], key_id.as_str());
    let again = send_import(url("?dryRun=false"), ADMIN.to_string(), body.clone()).await;
    assert_eq!(again.body["totals"]["unchanged"], 1);
    server.shutdown().await;
}

const BLOCK_IMPORT_AUDIT: &str = "ALTER TABLE auth_audit ADD CONSTRAINT test_no_import \
     CHECK (event IS DISTINCT FROM 'import') NOT VALID";
const UNBLOCK_IMPORT_AUDIT: &str = "ALTER TABLE auth_audit DROP CONSTRAINT test_no_import";

#[tokio::test]
async fn failed_audit_is_flagged_in_report() {
    let (_scene, server) = start_native_with(AuthAdminConfig {
        auth_import: true,
        ..settings()
    })
    .await;
    let base = http_base(&server);
    let pool = server.pool();
    sqlx::query(BLOCK_IMPORT_AUDIT).execute(pool).await.unwrap();

    // Through the library (the CLI prints this report and exits with 4).
    let bytes = file(&[json!({"userId": "usr_a1", "verifiedEmails": ["a1@x.test"]})]);
    let report = run(&server, &bytes, false).await.unwrap();
    assert_eq!(report.totals.created, 1);
    assert!(!report.audit_written);
    assert_eq!(report.exit_code(), auth_import::EXIT_AUDIT_NOT_WRITTEN);
    assert_eq!(report.exit_code(), 4);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["auditWritten"], false);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_users WHERE user_id = 'usr_a1'").await, 1, "the record was committed");
    assert_eq!(count(pool, "SELECT count(*) FROM auth_audit WHERE event = 'import'").await, 0);
    // The dry-run writes no audit: the field is omitted.
    let dry = run(&server, &file(&[json!({"userId": "usr_a2", "verifiedEmails": ["a2@x.test"]})]), true).await.unwrap();
    assert!(dry.audit_written);
    assert!(serde_json::to_value(&dry).unwrap().get("auditWritten").is_none());
    assert_eq!(dry.exit_code(), 0);
    // A report with conflicts and no audit exits with 3: the 4 does not hide the conflicts. The
    // report still says `auditWritten: false`.
    let conflict = file(&[json!({"userId": "usr_other", "verifiedEmails": ["a1@x.test"]})]);
    let mixed = run(&server, &conflict, false).await.unwrap();
    assert_eq!(mixed.totals.conflict, 1);
    assert!(!mixed.audit_written);
    assert_eq!(mixed.exit_code(), 3);
    assert_eq!(serde_json::to_value(&mixed).unwrap()["auditWritten"], false);

    // Over HTTP: 200 with the report and the flag.
    let body = file(&[json!({"userId": "usr_h1", "verifiedEmails": ["h1@x.test"]})]);
    let reply = send("POST", &format!("{base}/admin/auth/import?dryRun=false"), Some(ADMIN), Some(body), &[]).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.body["totals"]["created"], 1);
    assert_eq!(reply.body["auditWritten"], false);
    assert_eq!(count(pool, "SELECT count(*) FROM auth_users WHERE user_id = 'usr_h1'").await, 1);

    // With the audit back, another run writes it and the field is omitted.
    sqlx::query(UNBLOCK_IMPORT_AUDIT).execute(pool).await.unwrap();
    let again = run(&server, &bytes, false).await.unwrap();
    assert_eq!(again.totals.unchanged, 1);
    assert!(again.audit_written);
    assert_eq!(again.exit_code(), 0);
    assert!(serde_json::to_value(&again).unwrap().get("auditWritten").is_none());
    assert_eq!(count(pool, "SELECT count(*) FROM auth_audit WHERE event = 'import'").await, 1);
    server.shutdown().await;
}

/// Opens an import upload over TCP that sends only `sent` bytes of the body and then
/// waits. The `Content-Length` is that of the whole body.
async fn partial_upload(base: &str, body: &[u8], sent: usize) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let addr = base.trim_start_matches("http://").to_string();
    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let request = format!(
        "POST /admin/auth/import?dryRun=false HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {ADMIN}\r\n\
         Content-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.write_all(&body[..sent]).await.unwrap();
    stream.flush().await.unwrap();
    stream
}

/// Waits, with a deadline, until `want` import handlers are inside the body read.
async fn wait_uploads_reading(server: &TestServer, want: usize) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let now = vitral::auth_admin::test_import_uploads_reading(&server.engine);
        if now == want {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "import reads: {now}, expected {want}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Reads the whole response of a TCP upload, with a deadline.
async fn read_reply(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut response = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("the response never arrived")
        .unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn slow_upload_does_not_take_import_slot() {
    use tokio::io::AsyncWriteExt;
    let (_scene, server) = start_native_with(AuthAdminConfig {
        auth_import: true,
        ..settings()
    })
    .await;
    let base = http_base(&server);
    let slow_body = file(&[json!({"userId": "usr_slow", "verifiedEmails": ["slow@x.test"]})]);
    let half = slow_body.len() / 2;

    // An upload that sends half the body and then waits. The test continues only once
    // its handler is inside the body read: if the slot were taken before reading, the
    // slot would already be busy here.
    assert_eq!(
        vitral::auth_admin::test_import_uploads_reading(&server.engine),
        0
    );
    let mut slow = partial_upload(&base, &slow_body, half).await;
    wait_uploads_reading(&server, 1).await;
    assert!(
        vitral::auth_admin::test_hold_import_slot(&server.engine).is_some(),
        "the slow upload took the slot"
    );

    // Another import in the same process runs meanwhile.
    let other = file(&[json!({"userId": "usr_fast", "verifiedEmails": ["fast@x.test"]})]);
    let fast = send("POST", &format!("{base}/admin/auth/import?dryRun=false"), Some(ADMIN), Some(other), &[]).await;
    assert_eq!(fast.status, 200, "{}", fast.text);
    assert_eq!(fast.body["totals"]["created"], 1);
    assert_eq!(
        vitral::auth_admin::test_import_uploads_reading(&server.engine),
        1,
        "the slow one is still reading"
    );

    // The slow upload finishes and runs with the slot it takes after reading.
    slow.write_all(&slow_body[half..]).await.unwrap();
    slow.flush().await.unwrap();
    let text = read_reply(&mut slow).await;
    assert!(text.starts_with("HTTP/1.1 200"), "{}", text.lines().next().unwrap_or(""));
    wait_uploads_reading(&server, 0).await;
    assert_eq!(count(server.pool(), "SELECT count(*) FROM auth_users WHERE user_id IN ('usr_slow', 'usr_fast')").await, 2);
    server.shutdown().await;
}

#[tokio::test]
async fn import_uploads_are_capped() {
    use tokio::io::AsyncWriteExt;
    let (_scene, server) = start_native_with(AuthAdminConfig {
        auth_import: true,
        ..settings()
    })
    .await;
    let base = http_base(&server);
    assert_eq!(vitral::auth_admin::MAX_IMPORT_UPLOADS, 2);
    let body_a = file(&[json!({"userId": "usr_cap_a", "verifiedEmails": ["cap-a@x.test"]})]);
    let body_b = file(&[json!({"userId": "usr_cap_b", "verifiedEmails": ["cap-b@x.test"]})]);

    // Two half-finished uploads fill the read slots.
    let slow_a = partial_upload(&base, &body_a, body_a.len() / 2).await;
    let mut slow_b = partial_upload(&base, &body_b, body_b.len() / 2).await;
    wait_uploads_reading(&server, 2).await;

    // The third sends only the headers: if the handler read the body, the response would
    // never arrive. It gets 429 `uploads_busy`, distinct from the slot's `busy`, with `no-store`.
    let body_c = file(&[json!({"userId": "usr_cap_c", "verifiedEmails": ["cap-c@x.test"]})]);
    let mut third = partial_upload(&base, &body_c, 0).await;
    let text = read_reply(&mut third).await;
    assert!(text.starts_with("HTTP/1.1 429"), "{}", text.lines().next().unwrap_or(""));
    assert!(text.contains("\"uploads_busy\""), "{text}");
    assert!(
        text.to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "{text}"
    );
    assert_eq!(
        vitral::auth_admin::test_import_uploads_reading(&server.engine),
        2,
        "the rejection did not take a read slot"
    );
    // Through the HTTP client too, and an oversized `Content-Length` is still 413.
    let busy = send("POST", &format!("{base}/admin/auth/import?dryRun=false"), Some(ADMIN), Some(body_c.clone()), &[]).await;
    assert_eq!(busy.status, 429, "{}", busy.text);
    assert_eq!(busy.code(), "uploads_busy");
    assert_eq!(busy.header("cache-control").as_deref(), Some("no-store"));
    let big = vec![b' '; vitral::auth_admin::MAX_IMPORT_BODY + 1];
    let too_large = send("POST", &format!("{base}/admin/auth/import?dryRun=false"), Some(ADMIN), Some(big), &[]).await;
    assert_eq!(too_large.status, 413, "{}", too_large.text);
    assert_eq!(count(server.pool(), "SELECT count(*) FROM auth_users WHERE user_id = 'usr_cap_c'").await, 0);

    // An upload that is cut off releases its read slot.
    drop(slow_a);
    wait_uploads_reading(&server, 1).await;
    // The other one finishes and runs.
    slow_b.write_all(&body_b[body_b.len() / 2..]).await.unwrap();
    slow_b.flush().await.unwrap();
    let text = read_reply(&mut slow_b).await;
    assert!(text.starts_with("HTTP/1.1 200"), "{}", text.lines().next().unwrap_or(""));
    wait_uploads_reading(&server, 0).await;

    // With the read slots free, uploads go through again.
    let again = send("POST", &format!("{base}/admin/auth/import?dryRun=false"), Some(ADMIN), Some(body_c), &[]).await;
    assert_eq!(again.status, 200, "{}", again.text);
    assert_eq!(again.body["totals"]["created"], 1);
    assert_eq!(
        vitral::auth_admin::test_import_uploads_reading(&server.engine),
        0
    );
    let users =
        "SELECT count(*) FROM auth_users WHERE user_id IN ('usr_cap_a', 'usr_cap_b', 'usr_cap_c')";
    assert_eq!(
        count(server.pool(), users).await,
        2,
        "the cut-off upload did not run"
    );
    server.shutdown().await;
}
