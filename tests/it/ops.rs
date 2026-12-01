use std::path::PathBuf;

use vitral::harness::{TestServer, WsClient};
use vitral::transfer::ImportMode;
use serde_json::json;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ops")
}

async fn jobs(server: &TestServer) -> Vec<String> {
    sqlx::query_scalar("SELECT idempotency_key FROM jobs WHERE idempotency_key LIKE 'cron:%' ORDER BY idempotency_key")
        .fetch_all(server.pool())
        .await
        .unwrap()
}

async fn contacts(server: &TestServer) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT tenant_id || ':' || (data->>'name') || ':' || coalesce(data->>'status', '-') FROM documents \
         WHERE table_name = 'contacts' ORDER BY 1",
    )
    .fetch_all(server.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn cron_runs_once_per_slot() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    server.engine.sync_crons().await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM crons WHERE next_run > now()")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(server.engine.tick_crons().await.unwrap(), 0);

    // Three missed hours: it runs once, not three times.
    sqlx::query("UPDATE crons SET next_run = now() - interval '3 hours' WHERE name = 'hourly'")
        .execute(server.pool())
        .await
        .unwrap();
    let stale: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT next_run FROM crons WHERE name = 'hourly'").fetch_one(server.pool()).await.unwrap();
    assert_eq!(server.engine.tick_crons().await.unwrap(), 1);
    assert_eq!(server.engine.tick_crons().await.unwrap(), 0);
    assert_eq!(jobs(&server).await.len(), 1);

    // A process that restarts with the same overdue slot doesn't run it again.
    sqlx::query("UPDATE crons SET next_run = $1 WHERE name = 'hourly'")
        .bind(stale)
        .execute(server.pool())
        .await
        .unwrap();
    assert_eq!(server.engine.tick_crons().await.unwrap(), 0);
    assert_eq!(jobs(&server).await.len(), 1);

    // Syncing again (a restart) doesn't move an already scheduled slot.
    let before: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT next_run FROM crons WHERE name = 'mondays'").fetch_one(server.pool()).await.unwrap();
    server.engine.sync_crons().await.unwrap();
    let after: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT next_run FROM crons WHERE name = 'mondays'").fetch_one(server.pool()).await.unwrap();
    assert_eq!(before, after);

    // The job runs the internal function.
    server.tick_job().await.unwrap();
    let ticks: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'ticks' AND data->>'tag' = 'h'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(ticks, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn batched_migration_is_resumable() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for (i, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
        let r = c.mutate(&format!("m{i}"), "add", json!({"tenantId": "A", "name": name})).await.unwrap();
        assert_eq!(r["type"], "mutation_ok", "{r}");
    }
    let dry = vitral::migrations::run(&server.engine, "status_lead", true, None).await.unwrap();
    assert_eq!((dry.processed, dry.changed, dry.done), (5, 5, true));
    assert!(contacts(&server).await.iter().all(|c| c.ends_with(":-")));

    // One batch, then it stops.
    let p = vitral::migrations::run(&server.engine, "status_lead", false, Some(1)).await.unwrap();
    assert_eq!((p.processed, p.changed, p.done), (2, 2, false));
    let p = vitral::migrations::run(&server.engine, "status_lead", false, None).await.unwrap();
    assert_eq!((p.processed, p.changed, p.done), (5, 5, true));
    assert!(contacts(&server).await.iter().all(|c| c.ends_with(":lead")));
    let st = vitral::migrations::status(&server.engine).await.unwrap();
    let lead = st.iter().find(|m| m.0 == "status_lead").unwrap();
    assert!(lead.2.done);
    let again = vitral::migrations::run(&server.engine, "status_lead", false, None).await.unwrap();
    assert_eq!(again, p);
    assert!(vitral::migrations::run(&server.engine, "nope", false, None).await.is_err());
    server.shutdown().await;
}

#[tokio::test]
async fn export_and_import_by_tenant() {
    let src = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&src.url).await.unwrap();
    for (i, (t, name)) in [("A", "ana"), ("A", "beto"), ("B", "caro")].iter().enumerate() {
        let r = c.mutate(&format!("m{i}"), "add", json!({"tenantId": t, "name": name})).await.unwrap();
        assert_eq!(r["type"], "mutation_ok", "{r}");
    }
    let tmp = std::env::temp_dir().join(format!("vitral-export-{}.zip", ulid::Ulid::new()));
    let all = std::env::temp_dir().join(format!("vitral-export-{}.zip", ulid::Ulid::new()));
    let s = vitral::transfer::export(&src.engine, &tmp, Some("A")).await.unwrap();
    assert_eq!(s.tables, vec![("contacts".to_string(), 2)]);
    vitral::transfer::export(&src.engine, &all, None).await.unwrap();

    let dst = TestServer::start(&dir(), false).await.unwrap();
    let s = vitral::transfer::import(&dst.engine, &tmp, None, ImportMode::Append, Some("A")).await.unwrap();
    assert_eq!(s.tables, vec![("contacts".to_string(), 2)]);
    assert_eq!(contacts(&dst).await, vec!["A:ana:-", "A:beto:-"]);
    // Appending again clashes on the ids; nothing is written.
    assert!(vitral::transfer::import(&dst.engine, &tmp, None, ImportMode::Append, None).await.is_err());
    // With --tenant A, the full zip carries a document of B's: the whole import is rejected.
    assert!(vitral::transfer::import(&dst.engine, &all, None, ImportMode::Replace, Some("A")).await.is_err());
    assert_eq!(contacts(&dst).await.len(), 2);
    // A zip of A with --tenant B is rejected.
    assert!(vitral::transfer::import(&dst.engine, &tmp, None, ImportMode::Replace, Some("B")).await.is_err());
    // Replace from the full zip leaves everything as it was in the source.
    vitral::transfer::import(&dst.engine, &all, Some("contacts"), ImportMode::Replace, None).await.unwrap();
    assert_eq!(contacts(&dst).await, contacts(&src).await);
    // The search index is up to date.
    let hits: i64 = sqlx::query_scalar("SELECT count(*) FROM search_index WHERE table_name = 'contacts'")
        .fetch_one(dst.pool())
        .await
        .unwrap();
    assert_eq!(hits, 3);
    // --replace from a zip of A without --tenant replaces only A: B is still there.
    vitral::transfer::import(&dst.engine, &tmp, None, ImportMode::Replace, None).await.unwrap();
    assert_eq!(contacts(&dst).await, vec!["A:ana:-", "A:beto:-", "B:caro:-"]);
    assert!(!tmp.with_extension("zip.part").exists());
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&all);
    src.shutdown().await;
    dst.shutdown().await;
}

#[tokio::test]
async fn import_and_mutations_at_once_subscriber_sees_everything() {
    let src = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&src.url).await.unwrap();
    for i in 0..30 {
        let r = c.mutate(&format!("s{i}"), "add", json!({"tenantId": "A", "name": format!("i{i}")})).await.unwrap();
        assert_eq!(r["type"], "mutation_ok", "{r}");
    }
    let zip = std::env::temp_dir().join(format!("vitral-export-{}.zip", ulid::Ulid::new()));
    vitral::transfer::export(&src.engine, &zip, Some("A")).await.unwrap();
    src.shutdown().await;

    let dst = TestServer::start(&dir(), false).await.unwrap();
    let watcher = WsClient::connect(&dst.url).await.unwrap();
    let first = watcher.subscribe("w", "list", json!({"tenantId": "A"})).await.unwrap();
    assert_eq!(first["result"], 0, "{first}");
    let writer = WsClient::connect(&dst.url).await.unwrap();
    let engine = dst.engine.clone();
    let path = zip.clone();
    let import = tokio::spawn(async move {
        vitral::transfer::import(&engine, &path, None, ImportMode::Append, None).await
    });
    for i in 0..20 {
        let r = writer.mutate(&format!("m{i}"), "add", json!({"tenantId": "A", "name": format!("m{i}")})).await.unwrap();
        assert_eq!(r["type"], "mutation_ok", "{r}");
    }
    import.await.unwrap().unwrap();
    let last = watcher
        .wait_match(|m| m["id"] == "w" && m["result"] == 50, std::time::Duration::from_secs(15))
        .await;
    assert!(last.is_ok(), "the subscriber did not see all 50 rows: {:?}", watcher.results("w").last());
    let _ = std::fs::remove_file(&zip);
    dst.shutdown().await;
}

#[tokio::test]
async fn dry_run_writes_nothing() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for name in ["ana", "beto"] {
        c.mutate(name, "add", json!({"tenantId": "A", "name": name})).await.unwrap();
    }
    let before = jobs(&server).await.len();
    let dry = vitral::migrations::run(&server.engine, "with_effects", true, None).await.unwrap();
    assert_eq!(dry.changed, 2);
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'audit'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(audit, 0, "the handler wrote during dry-run");
    assert_eq!(jobs(&server).await.len(), before, "the handler scheduled during dry-run");
    let status: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM documents WHERE table_name = 'contacts' AND data ? 'status'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(status, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn scene_cannot_use_cron_prefix() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.mutate("m", "scheduleWithKey", json!({"key": "cron:hourly:0"})).await.unwrap();
    assert!(r["message"].as_str().unwrap_or("").contains("cron:"), "{r}");
    let r = c.mutate("n", "scheduleWithKey", json!({"key": "mine:1"})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    server.shutdown().await;
}
