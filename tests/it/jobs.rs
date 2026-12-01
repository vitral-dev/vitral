use vitral::harness::{self, TestServer, WsClient};
use vitral::jobs::{self, JobTick};
use serde_json::json;

#[tokio::test]
async fn failed_mutation_leaves_no_job() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let msg = client
        .mutate(
            "m1",
            "scheduleReminder",
            json!({"tenantId": "A", "title": "Reminder", "runAt": 0, "fail": true}),
        )
        .await
        .unwrap();
    assert_eq!(msg["type"], "error", "{msg}");
    assert!(
        msg["message"].as_str().unwrap_or("").contains("fail"),
        "{msg}"
    );
    let jobs: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM jobs")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let reminders: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM documents WHERE table_name = 'reminders'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(jobs, 0);
    assert_eq!(reminders, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn committed_mutation_keeps_job() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let run_at = 1_900_000_000_000_i64;
    let msg = client
        .mutate(
            "m1",
            "scheduleReminder",
            json!({"tenantId": "A", "title": "Reminder", "runAt": run_at, "fail": false}),
        )
        .await
        .unwrap();
    assert_eq!(msg["type"], "mutation_ok", "{msg}");
    let row: (String, String, i64) = sqlx::query_as(
        "SELECT status, name, (extract(epoch FROM run_at) * 1000)::bigint FROM jobs",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(row.0, "pending");
    assert_eq!(row.1, "markReminderDue");
    assert!((row.2 - run_at).abs() < 2_000, "run_at {}", row.2);
    server.shutdown().await;
}

#[tokio::test]
async fn two_workers_do_not_claim_same_job() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let msg = client
        .mutate(
            "m1",
            "scheduleReminder",
            json!({"tenantId": "A", "title": "Reminder", "runAt": 0, "fail": false}),
        )
        .await
        .unwrap();
    assert_eq!(msg["type"], "mutation_ok", "{msg}");

    let mut tx1 = server.pool().begin().await.unwrap();
    let mut tx2 = server.pool().begin().await.unwrap();
    let (left, right) = tokio::join!(jobs::try_claim(&mut tx1), jobs::try_claim(&mut tx2));
    let left = left.unwrap();
    let right = right.unwrap();
    let winners = left.is_some() as u8 + right.is_some() as u8;
    assert_eq!(winners, 1, "left={left:?} right={right:?}");
    tx1.rollback().await.unwrap();
    tx2.rollback().await.unwrap();

    let tick = server.tick_job().await.unwrap();
    assert_eq!(tick, JobTick::Ran);
    let again = server.tick_job().await.unwrap();
    assert_eq!(again, JobTick::Empty);

    let data: serde_json::Value = sqlx::query_scalar(
        "SELECT data FROM documents WHERE table_name = 'reminders'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(data["due"], true);
    assert_eq!(harness::as_i64(&data["fires"]), 1);
    server.shutdown().await;
}

#[test]
fn wait_between_retries_grows_up_to_cap() {
    assert_eq!(jobs::retry_wait_secs(1), 5);
    assert_eq!(jobs::retry_wait_secs(2), 10);
    assert_eq!(jobs::retry_wait_secs(3), 20);
    assert_eq!(jobs::retry_wait_secs(30), 600);
}

#[tokio::test]
async fn failing_job_waits_longer_each_time() {
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    sqlx::query(
        "INSERT INTO jobs (id, name, args, run_at, status, attempts) \
         VALUES (gen_random_uuid(), 'doesNotExist', '{}', now(), 'pending', 0)",
    )
    .execute(server.pool())
    .await
    .unwrap();
    let wait = || async {
        sqlx::query_as::<_, (i32, f64)>(
            "SELECT attempts, extract(epoch FROM run_at - now())::float8 FROM jobs",
        )
        .fetch_one(server.pool())
        .await
        .unwrap()
    };
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    let (n, secs) = wait().await;
    assert_eq!(n, 1);
    assert!((3.0..=6.0).contains(&secs), "{secs}");
    sqlx::query("UPDATE jobs SET run_at = now()").execute(server.pool()).await.unwrap();
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    let (n, secs) = wait().await;
    assert_eq!(n, 2);
    assert!((8.0..=11.0).contains(&secs), "{secs}");
    server.shutdown().await;
}

#[tokio::test]
async fn cleanup_deletes_old_finished_jobs() {
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    for (status, age) in [("done", 30), ("failed", 30), ("done", 1), ("pending", 30)] {
        sqlx::query(
            "INSERT INTO jobs (id, name, args, run_at, status, attempts) \
             VALUES (gen_random_uuid(), 'x', '{}', now() - make_interval(days => $2), $1, 0)",
        )
        .bind(status)
        .bind(age)
        .execute(server.pool())
        .await
        .unwrap();
    }
    assert_eq!(jobs::cleanup(server.pool()).await.unwrap(), 2);
    let left: Vec<String> = sqlx::query_scalar("SELECT status FROM jobs ORDER BY status")
        .fetch_all(server.pool())
        .await
        .unwrap();
    assert_eq!(left, vec!["done", "pending"]);
    server.shutdown().await;
}

#[tokio::test]
async fn mutation_job_owned_by_another_runner_is_not_marked_done() {
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    client
        .mutate("m1", "scheduleReminder", json!({"tenantId": "A", "title": "Reminder", "runAt": 0, "fail": false}))
        .await
        .unwrap();
    // While it runs, another runner takes over the job (as recover_stale would).
    let pool = server.pool().clone();
    let steal = tokio::spawn(async move {
        for _ in 0..200 {
            let n = sqlx::query("UPDATE jobs SET locked_by = 'other' WHERE status = 'running'")
                .execute(&pool)
                .await
                .unwrap()
                .rows_affected();
            if n > 0 {
                return true;
            }
            tokio::task::yield_now().await;
        }
        false
    });
    let tick = server.tick_job().await.unwrap();
    if steal.await.unwrap() {
        assert_eq!(tick, JobTick::Failed);
        let fires: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM documents WHERE table_name = 'reminders' AND (data->>'due')::bool",
        )
        .fetch_one(server.pool())
        .await
        .unwrap();
        assert_eq!(fires, 0, "wrote without owning the job");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn cron_slot_is_claimed_before_the_queue() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    // An older general job and a newer cron slot, both overdue.
    for (key, ago) in [("normal-1", 60), ("cron:demo:1", 1)] {
        sqlx::query(
            "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status, attempts) \
             VALUES ($1, 'markReminderDue', '{}', $2, now() - make_interval(secs => $3), 'pending', 0)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(key)
        .bind(ago as f64)
        .execute(server.pool())
        .await
        .unwrap();
    }
    let pool = server.pool().clone();
    let key_of = |job: Option<jobs::ClaimedJob>| {
        let pool = pool.clone();
        async move {
            let id = job.expect("should have claimed a job").id;
            sqlx::query_scalar::<_, String>("SELECT idempotency_key FROM jobs WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let mut tx = server.pool().begin().await.unwrap();
    let plain = jobs::try_claim(&mut tx).await.unwrap();
    assert_eq!(key_of(plain).await, "normal-1", "the general queue still goes in run_at order");
    tx.rollback().await.unwrap();

    for lane in [jobs::Lane::Any, jobs::Lane::Cron] {
        let mut tx = server.pool().begin().await.unwrap();
        let first = jobs::claim(&mut tx, lane).await.unwrap();
        assert_eq!(key_of(first).await, "cron:demo:1", "{lane:?}");
        tx.rollback().await.unwrap();
    }

    // With no cron slots, a cron worker doesn't take general jobs.
    sqlx::query("DELETE FROM jobs WHERE idempotency_key LIKE 'cron:%'")
        .execute(server.pool())
        .await
        .unwrap();
    let mut tx = server.pool().begin().await.unwrap();
    assert!(jobs::claim(&mut tx, jobs::Lane::Cron).await.unwrap().is_none());
    let any = jobs::claim(&mut tx, jobs::Lane::Any).await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(key_of(any).await, "normal-1");
    server.shutdown().await;
}

#[tokio::test]
async fn claimed_and_abandoned_job_counts_an_attempt() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    // Three `running` jobs: two claimed 10 minutes ago by a process that is gone (one with
    // attempts to spare and one on its last) and one just claimed. `run_at` is in the future: the
    // tick recovers them but doesn't run them again.
    let spare = uuid::Uuid::new_v4();
    let last = uuid::Uuid::new_v4();
    let live = uuid::Uuid::new_v4();
    for (id, attempts, ago) in [
        (spare, 0, 600),
        (last, vitral::limits::JOB_FAIL_AT - 1, 600),
        (live, 0, 1),
    ] {
        sqlx::query(
            "INSERT INTO jobs (id, name, args, run_at, status, attempts, locked_at, locked_by) \
             VALUES ($1, 'markReminderDue', '{}', now() + interval '1 hour', 'running', $2, \
                     now() - make_interval(secs => $3), 'dead')",
        )
        .bind(id)
        .bind(attempts)
        .bind(ago as f64)
        .execute(server.pool())
        .await
        .unwrap();
    }
    server.tick_job().await.unwrap();
    let row = |id: uuid::Uuid| {
        let pool = server.pool().clone();
        async move {
            sqlx::query_as::<_, (String, i32, Option<String>, Option<String>)>(
                "SELECT status, attempts, last_error, locked_by FROM jobs WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let stale = Some(jobs::STALE_ERROR.to_string());
    assert_eq!(row(spare).await, ("pending".into(), 1, stale.clone(), None));
    assert_eq!(
        row(last).await,
        ("failed".into(), vitral::limits::JOB_FAIL_AT, stale, None)
    );
    assert_eq!(row(live).await, ("running".into(), 0, None, Some("dead".into())));
    // Another pass doesn't count again: they are no longer `running`.
    server.tick_job().await.unwrap();
    assert_eq!(row(spare).await.1, 1);
    assert_eq!(row(last).await.1, vitral::limits::JOB_FAIL_AT);
    server.shutdown().await;
}
