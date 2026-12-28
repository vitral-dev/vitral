//! The device summary and `last_seen_at` of a session, closing the other sessions, and the
//! `new_device` notice. Never prints tokens, codes, or passwords.

use serde_json::{Value, json};
use vitral::auth_session::{self, LAST_SEEN_THROTTLE_SECS, Live};
use vitral::harness::{self, TestServer, WsClient};
use vitral::jobs::JobTick;

use crate::support::{
    EnvGuard, GithubMock, Reply, Scene, config, count, env_lock, get, github_sign_in_with,
    http_base, notices, now_step, post, refresh, seed_password_user, send, sign_in_from, start,
    start_native,
};

const EMAIL: &str = "ana@x.test";
const CHROME_MAC: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const CHROME_MAC_NEXT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36";
const FIREFOX_LINUX: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0";
const SAFARI_IOS: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
const EDGE_WINDOWS: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.2903.51";

fn text(body: &Value, key: &str) -> String {
    body[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}"))
        .to_string()
}

fn sid_of(access: &str) -> String {
    use base64::Engine as _;
    let payload = access.split('.').nth(1).unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .unwrap();
    text(&serde_json::from_slice(&bytes).unwrap(), "sid")
}

/// Signs in with the password from that `User-Agent`. Returns the access and refresh tokens.
async fn enter(base: &str, user_agent: &str) -> (String, String) {
    let reply = sign_in_from(base, EMAIL, user_agent).await;
    assert_eq!(reply.status, 200);
    (
        text(&reply.body, "accessToken"),
        text(&reply.body, "refreshToken"),
    )
}

async fn sessions(base: &str, access: &str) -> Vec<Value> {
    let reply = get(&format!("{base}/auth/sessions"), access).await;
    assert_eq!(reply.status, 200);
    reply.body["sessions"].as_array().unwrap().clone()
}

async fn revoke_others(base: &str, access: &str) -> Reply {
    post(&format!("{base}/auth/sessions/revoke-others"), access, "").await
}

/// `device` and whether `last_seen_at` is set.
async fn metadata(pool: &sqlx::PgPool, sid: &str) -> (Option<String>, bool) {
    sqlx::query_as("SELECT device, last_seen_at IS NOT NULL FROM auth_sessions WHERE id = $1")
        .bind(sid)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The devices of the `new_device` notices, oldest first.
async fn device_notices(pool: &sqlx::PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT args->>'device' FROM jobs WHERE args->>'template' = 'new_device' ORDER BY run_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A mail code from its `sendEmail` job.
async fn mail_code(pool: &sqlx::PgPool, template: &str) -> String {
    sqlx::query_scalar(
        "SELECT args->>'code' FROM jobs WHERE args->>'template' = $1 ORDER BY run_at DESC LIMIT 1",
    )
    .bind(template)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A public POST from that `User-Agent`.
async fn post_from(url: &str, user_agent: &str, body: Value) -> Reply {
    let body = Some(body.to_string().into_bytes());
    send("POST", url, None, body, &[("user-agent", user_agent)]).await
}

#[tokio::test]
async fn a_session_keeps_the_summary_and_nothing_else_of_the_user_agent() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "ana", EMAIL).await;
    let (access, _) = enter(&base, CHROME_MAC).await;
    enter(&base, SAFARI_IOS).await;

    let (device, seen): (String, bool) =
        sqlx::query_as("SELECT device, last_seen_at = created_at FROM auth_sessions WHERE id = $1")
            .bind(sid_of(&access))
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(device, "Chrome on macOS");
    assert!(seen, "last_seen_at does not start at the sign-in");

    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT to_jsonb(s)::text FROM auth_sessions s UNION ALL SELECT to_jsonb(j)::text FROM jobs j \
         UNION ALL SELECT to_jsonb(a)::text FROM auth_audit a",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(stored.len() >= 5);
    for row in stored {
        for raw in ["Mozilla", "AppleWebKit", "131.0", "iPhone", "127.0.0.1"] {
            assert!(!row.contains(raw), "a row holds {raw}");
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn the_list_has_the_device_the_last_use_and_the_current_session() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    seed_password_user(&server, "ana", EMAIL).await;
    // A session from before the columns.
    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, created_at, expires_at) \
         VALUES ('old', 'ana', now() - interval '1 day', now() + interval '1 day')",
    )
    .execute(server.pool())
    .await
    .unwrap();
    let (laptop, _) = enter(&base, CHROME_MAC).await;
    let (phone, _) = enter(&base, SAFARI_IOS).await;

    for (asking, current) in [
        (&laptop, [false, true, false]),
        (&phone, [false, false, true]),
    ] {
        let rows = sessions(&base, asking).await;
        let ids: Vec<&str> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["old", &sid_of(&laptop), &sid_of(&phone)]);
        let devices: Vec<&str> = rows
            .iter()
            .map(|row| row["device"].as_str().unwrap())
            .collect();
        assert_eq!(devices, ["Unknown", "Chrome on macOS", "Safari on iOS"]);
        let marks: Vec<bool> = rows
            .iter()
            .map(|row| row["current"].as_bool().unwrap())
            .collect();
        assert_eq!(marks, current);
        for row in &rows {
            assert_eq!(row["lastSeenAt"], row["createdAt"]);
            assert_eq!(row.as_object().unwrap().len(), 6);
        }
    }
    server.shutdown().await;
}

/// Puts `last_seen_at` of `sid` that many seconds in the past.
async fn backdate(pool: &sqlx::PgPool, sid: &str, secs: i64) {
    sqlx::query(
        "UPDATE auth_sessions SET last_seen_at = now() - ($2::bigint * interval '1 second') WHERE id = $1",
    )
    .bind(sid)
    .bind(secs)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn last_seen_is_written_once_per_window() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "ana", EMAIL).await;
    let (access, refresh_token) = enter(&base, CHROME_MAC).await;
    let sid = sid_of(&access);
    // Counts the writes the engine makes. `backdate` moves the clock back and does not count.
    for sql in [
        "CREATE TABLE seen_writes (at timestamptz)",
        "CREATE FUNCTION count_seen() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO seen_writes VALUES (now()); RETURN NULL; END $$",
        "CREATE TRIGGER count_seen AFTER UPDATE ON auth_sessions FOR EACH ROW \
         WHEN (NEW.last_seen_at > OLD.last_seen_at) EXECUTE FUNCTION count_seen()",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let writes = || count(pool, "SELECT count(*)::bigint FROM seen_writes");
    let commits = || count(pool, "SELECT count(*)::bigint FROM commits");
    let before = commits().await;
    let url = format!("{base}/auth/sessions");

    for _ in 0..5 {
        assert_eq!(get(&url, &access).await.status, 200);
    }
    backdate(pool, &sid, LAST_SEEN_THROTTLE_SECS - 30).await;
    assert_eq!(get(&url, &access).await.status, 200);
    assert_eq!(writes().await, 0, "a request inside the window wrote");

    backdate(pool, &sid, LAST_SEEN_THROTTLE_SECS + 30).await;
    // The fan-out asks whether the session is open without the user doing anything.
    let live = auth_session::session_live(pool, &sid, "ana").await.unwrap();
    assert_eq!(live, Live::Open);
    assert_eq!(writes().await, 0, "the fan-out's read counted as activity");
    let burst = futures_util::future::join_all((0..8).map(|_| get(&url, &access))).await;
    assert!(burst.iter().all(|reply| reply.status == 200));
    assert_eq!(writes().await, 1, "a burst has to write once");
    let recent: bool = sqlx::query_scalar(
        "SELECT last_seen_at > now() - interval '1 minute' FROM auth_sessions WHERE id = $1",
    )
    .bind(&sid)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(recent);

    backdate(pool, &sid, LAST_SEEN_THROTTLE_SECS + 30).await;
    assert_eq!(refresh(&base, &refresh_token).await.status, 200);
    assert_eq!(writes().await, 2, "a refresh is activity");

    let socket = WsClient::connect_anonymous(&server.url).await.unwrap();
    socket.authenticate(Some(&access)).await.unwrap();
    backdate(pool, &sid, LAST_SEEN_THROTTLE_SECS + 30).await;
    let first = socket.subscribe("me", "whoami", json!({})).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    assert_eq!(writes().await, 3, "a WebSocket call is activity");

    assert_eq!(
        commits().await,
        before,
        "moving last_seen_at woke the fan-out"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn closing_the_other_sessions_keeps_this_one_and_cuts_their_subscriptions() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "ana", EMAIL).await;
    seed_password_user(&server, "beto", "beto@x.test").await;
    let (keep, keep_refresh) = enter(&base, CHROME_MAC).await;
    let (phone, phone_refresh) = enter(&base, SAFARI_IOS).await;
    let (tablet, _) = enter(&base, SAFARI_IOS).await;
    // An already-expired session must not be counted or audited by revoke-others.
    let (expired, _) = enter(&base, CHROME_MAC).await;
    let expired_sid = sid_of(&expired);
    sqlx::query("UPDATE auth_sessions SET expires_at = now() - interval '1 day' WHERE id = $1")
        .bind(&expired_sid)
        .execute(pool)
        .await
        .unwrap();
    let stranger = sign_in_from(&base, "beto@x.test", SAFARI_IOS).await;
    let stranger = text(&stranger.body, "accessToken");

    let mut sockets = Vec::new();
    for access in [&keep, &phone, &tablet, &stranger] {
        let socket = WsClient::connect_anonymous(&server.url).await.unwrap();
        socket.authenticate(Some(access)).await.unwrap();
        let first = socket.subscribe("me", "whoami", json!({})).await.unwrap();
        assert_eq!(first["type"], "result", "{first}");
        harness::settle_fanout(&server.engine, &socket).await;
        sockets.push(socket);
    }

    let url = format!("{base}/auth/sessions/revoke-others");
    assert_eq!(send("POST", &url, None, None, &[]).await.status, 401);
    let evil = send(
        "POST",
        &url,
        Some(&keep),
        None,
        &[("origin", "https://evil.test")],
    )
    .await;
    assert_eq!(evil.status, 403);
    assert_eq!(sessions(&base, &keep).await.len(), 3);

    let done = revoke_others(&base, &keep).await;
    assert_eq!(done.status, 200, "{}", done.text);
    assert_eq!(done.body, json!({"ok": true, "revoked": 2}));

    for (index, socket) in sockets.iter().enumerate() {
        harness::settle_fanout(&server.engine, socket).await;
        let last = socket.messages("me").last().cloned().unwrap();
        let cut = last["type"] == "error" && last["message"] == "NOT_LOGGED_IN";
        assert_eq!(cut, index == 1 || index == 2, "subscription {index}");
    }
    let called = sockets[0].mutate(
        "m",
        "notes:add",
        json!({"tenantId": "auth-test", "title": "t"}),
    );
    assert_eq!(called.await.unwrap()["type"], "mutation_ok");

    for access in [&phone, &tablet] {
        assert_eq!(
            get(&format!("{base}/auth/sessions"), access).await.status,
            401
        );
        assert_eq!(metadata(pool, &sid_of(access)).await, (None, false));
    }
    assert_eq!(refresh(&base, &phone_refresh).await.status, 401);
    assert_eq!(refresh(&base, &keep_refresh).await.status, 200);
    assert_eq!(sessions(&base, &keep).await.len(), 1);
    assert_eq!(sessions(&base, &stranger).await.len(), 1);
    let audited = "SELECT count(*)::bigint FROM auth_audit WHERE event = 'revocation' AND user_id = 'ana' \
                   AND meta = '{}'";
    assert_eq!(count(pool, audited).await, 2);

    let again = revoke_others(&base, &keep).await;
    assert_eq!(again.body, json!({"ok": true, "revoked": 0}));
    assert_eq!(count(pool, audited).await, 2);
    // The already-expired session was left untouched (not revoked, not counted).
    let expired_revoked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM auth_sessions WHERE id = $1")
            .bind(&expired_sid)
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(expired_revoked.is_none(), "expired session must not be marked revoked");
    // A closed session cannot close the others.
    assert_eq!(revoke_others(&base, &phone).await.status, 401);
    server.shutdown().await;
}

/// Without the check under the lock, each request would close the other's session.
#[tokio::test]
async fn two_sessions_closing_each_other_leave_one_open() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let (_scene, server) = start_native().await;
    seed_password_user(&server, "ana", EMAIL).await;
    for _ in 0..10 {
        let one = auth_session::create_session(server.pool(), "ana")
            .await
            .unwrap();
        let two = auth_session::create_session(server.pool(), "ana")
            .await
            .unwrap();
        let (first, second) = tokio::join!(
            server.engine.revoke_other_sessions("ana", &one.session_id),
            server.engine.revoke_other_sessions("ana", &two.session_id),
        );
        assert!(first.is_ok() != second.is_ok(), "{first:?} {second:?}");
        let open = "SELECT count(*)::bigint FROM auth_sessions WHERE revoked_at IS NULL";
        assert_eq!(count(server.pool(), open).await, 1);
    }
    // Another user's session is not one to keep.
    let theirs = auth_session::create_session(server.pool(), "beto")
        .await
        .unwrap();
    let refused = server
        .engine
        .revoke_other_sessions("ana", &theirs.session_id)
        .await;
    assert_eq!(refused, Err(auth_session::SessionErr::NotLoggedIn));
    server.shutdown().await;
}

#[tokio::test]
async fn signing_out_and_expiring_clear_the_metadata() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "ana", EMAIL).await;
    let (out, _) = enter(&base, CHROME_MAC).await;
    let (expired, _) = enter(&base, CHROME_MAC).await;
    let (open, _) = enter(&base, CHROME_MAC).await;
    let sign_out = post(&format!("{base}/auth/sign-out"), &out, "").await;
    assert_eq!(sign_out.status, 200);
    assert_eq!(metadata(pool, &sid_of(&out)).await, (None, false));

    sqlx::query("UPDATE auth_sessions SET expires_at = now() WHERE id = $1")
        .bind(sid_of(&expired))
        .execute(pool)
        .await
        .unwrap();
    auth_session::sweep(pool).await.unwrap();
    assert_eq!(metadata(pool, &sid_of(&expired)).await, (None, false));
    assert_eq!(
        metadata(pool, &sid_of(&open)).await,
        (Some("Chrome on macOS".into()), true)
    );
    // The token of a closed session does not write the metadata again.
    for access in [&out, &expired] {
        assert_eq!(
            get(&format!("{base}/auth/sessions"), access).await.status,
            401
        );
        assert_eq!(metadata(pool, &sid_of(access)).await, (None, false));
    }
    server.shutdown().await;
}

#[tokio::test]
async fn only_a_summary_no_other_open_session_has_is_a_new_device() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();

    // Sign-up opens the first session.
    let started = post_from(
        &format!("{base}/auth/password/sign-up"),
        CHROME_MAC,
        json!({"email": EMAIL, "password": crate::support::PASSWORD}),
    )
    .await;
    let done = post_from(
        &format!("{base}/auth/password/verify"),
        CHROME_MAC,
        json!({
            "id": text(&started.body, "id"),
            "browserSecret": text(&started.body, "browserSecret"),
            "code": mail_code(pool, "verify_email").await,
        }),
    )
    .await;
    assert_eq!(done.status, 200);
    let first = text(&done.body, "accessToken");
    assert!(device_notices(pool).await.is_empty(), "sign-up");

    // A browser update is the same summary.
    enter(&base, CHROME_MAC_NEXT).await;
    assert!(device_notices(pool).await.is_empty(), "same device");

    let (firefox, _) = enter(&base, FIREFOX_LINUX).await;
    enter(&base, FIREFOX_LINUX).await;
    assert_eq!(device_notices(pool).await, ["Firefox on Linux"]);
    // A client with no usable User-Agent is a summary like any other.
    enter(&base, "curl/8.5.0").await;
    assert_eq!(device_notices(pool).await, ["Firefox on Linux", "Unknown"]);
    assert_eq!(notices(pool, EMAIL).await, ["new_device", "new_device"]);

    // Closed sessions do not count: Firefox is new again, and with nothing open nothing is.
    assert_eq!(revoke_others(&base, &first).await.status, 200);
    assert_eq!(
        get(&format!("{base}/auth/sessions"), &firefox).await.status,
        401
    );
    let (firefox, _) = enter(&base, FIREFOX_LINUX).await;
    assert_eq!(device_notices(pool).await.len(), 3);
    assert_eq!(revoke_others(&base, &firefox).await.status, 200);
    assert_eq!(
        post(&format!("{base}/auth/sign-out"), &firefox, "")
            .await
            .status,
        200
    );
    enter(&base, SAFARI_IOS).await;
    assert_eq!(device_notices(pool).await.len(), 3, "no other open session");

    // A session from before the column has no device to compare with.
    sqlx::query("UPDATE auth_sessions SET device = NULL")
        .execute(pool)
        .await
        .unwrap();
    enter(&base, CHROME_MAC).await;
    assert_eq!(
        device_notices(pool).await.len(),
        3,
        "nothing to compare with"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn every_sign_in_method_reports_a_new_device() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let _mock = GithubMock::start(91, EMAIL).await;
    let (_scene, server) = start(Some(&["password", "totp", "github", "magic", "otp"])).await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "ana", EMAIL).await;
    let (access, _) = enter(&base, CHROME_MAC).await;

    for (kind, user_agent) in [("magic", FIREFOX_LINUX), ("otp", SAFARI_IOS)] {
        // The device that completes the sign-in is the one that gets the session.
        let started = post_from(
            &format!("{base}/auth/email/{kind}"),
            CHROME_MAC,
            json!({"email": EMAIL}),
        )
        .await;
        let done = post_from(
            &format!("{base}/auth/email/{kind}/complete"),
            user_agent,
            json!({
                "id": text(&started.body, "id"),
                "browserSecret": text(&started.body, "browserSecret"),
                "code": mail_code(pool, kind).await,
            }),
        )
        .await;
        assert_eq!(done.status, 200, "{kind}");
    }
    assert_eq!(
        device_notices(pool).await,
        ["Firefox on Linux", "Safari on iOS"]
    );

    let linked = github_sign_in_with(&base, &[("user-agent", EDGE_WINDOWS)]).await;
    assert_eq!(linked.status, 200);
    assert_eq!(device_notices(pool).await[2..], ["Edge on Windows"]);

    let enroll = post(&format!("{base}/auth/totp/enroll"), &access, "{}").await;
    let code =
        vitral::auth_totp::code_for_step_b32(&text(&enroll.body, "secret"), now_step()).unwrap();
    let enrolled = post(
        &format!("{base}/auth/totp/enroll/complete"),
        &access,
        &json!({"code": code}).to_string(),
    )
    .await;
    let backup = enrolled.body["backupCodes"][0].as_str().unwrap();
    let opera = format!("{CHROME_MAC} OPR/115.0.0.0");
    let challenge = sign_in_from(&base, EMAIL, &opera).await;
    assert_eq!(challenge.body["mfaRequired"], true);
    assert_eq!(
        device_notices(pool).await.len(),
        3,
        "the first factor opened no session"
    );
    let done = post_from(
        &format!("{base}/auth/totp/verify"),
        &opera,
        json!({
            "id": text(&challenge.body, "id"),
            "mfaToken": text(&challenge.body, "mfaToken"),
            "backupCode": backup,
        }),
    )
    .await;
    assert_eq!(done.status, 200);
    assert_eq!(device_notices(pool).await[3..], ["Opera on macOS"]);
    server.shutdown().await;
}

/// `sendEmail` throwing in the worker. The cases where the job cannot even be queued are in
/// `auth_notice`.
#[tokio::test]
async fn a_send_email_that_throws_does_not_affect_the_sign_in() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let broken = r#"
internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), device: v.optional(v.string()) },
  handler: async () => { throw new Error("the mail provider is down"); },
});
"#;
    let scene = Scene::write_source(&config(Some(&["password"])), broken);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server);
    seed_password_user(&server, "ana", EMAIL).await;
    enter(&base, CHROME_MAC).await;
    let (access, _) = enter(&base, FIREFOX_LINUX).await;
    assert_eq!(device_notices(server.pool()).await, ["Firefox on Linux"]);
    let tick = server.tick_job().await.unwrap();
    assert!(matches!(tick, JobTick::Failed), "sendEmail did not throw");
    let sent = "SELECT count(*)::bigint FROM jobs WHERE status = 'done'";
    assert_eq!(count(server.pool(), sent).await, 0);
    assert_eq!(sessions(&base, &access).await.len(), 2);
    server.shutdown().await;
}
