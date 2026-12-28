//! Security notices by email: which change queues which `sendEmail` job, and that a notice that
//! cannot be queued does not stop the change it reports.
//! Never prints tokens, codes, or passwords.
#![allow(clippy::await_holding_lock)]

use serde_json::{Value, json};
use vitral::harness::TestServer;

use crate::support::{
    EnvGuard, GithubMock, PASSWORD, Scene, client, config, count, env_lock, github_sign_in,
    http_base, notices, now_step, seed_password_user, sign_in, sign_in_from, start_native,
};

const EMAIL: &str = "ana@x.test";
const NEXT_PASSWORD: &str = "secure-password-next";
const LAST_PASSWORD: &str = "secure-password-last";

async fn post(url: &str, bearer: Option<&str>, body: Value) -> (u16, Value) {
    let mut req = client()
        .post(url)
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    (
        status,
        serde_json::from_slice(&res.bytes().await.unwrap()).unwrap_or(Value::Null),
    )
}

async fn expect_post(url: &str, bearer: Option<&str>, body: Value) -> Value {
    let (status, reply) = post(url, bearer, body).await;
    assert_eq!(status, 200, "{url}: {}", reply["error"]);
    reply
}

fn text(body: &Value, key: &str) -> String {
    body[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}"))
        .to_string()
}

async fn access_of(base: &str, password: &str) -> String {
    let reply = sign_in(base, EMAIL, password).await;
    assert_eq!(reply.status, 200);
    text(&reply.body, "accessToken")
}

async fn change_password(base: &str, access: &str, from: &str, to: &str) {
    let body = json!({"currentPassword": from, "newPassword": to});
    expect_post(&format!("{base}/auth/password/change"), Some(access), body).await;
}

/// Turns TOTP on and off again. Returns after both changes have committed.
async fn totp_on_and_off(base: &str, access: &str) {
    let enrolled = expect_post(&format!("{base}/auth/totp/enroll"), Some(access), json!({})).await;
    let code =
        vitral::auth_totp::code_for_step_b32(&text(&enrolled, "secret"), now_step()).unwrap();
    let done = expect_post(
        &format!("{base}/auth/totp/enroll/complete"),
        Some(access),
        json!({"code": code}),
    )
    .await;
    let backup = done["backupCodes"][0].as_str().unwrap();
    expect_post(
        &format!("{base}/auth/totp/remove"),
        Some(access),
        json!({"backupCode": backup}),
    )
    .await;
}

async fn factor_events(server: &TestServer) -> i64 {
    count(
        server.pool(),
        "SELECT count(*)::bigint FROM auth_audit WHERE event IN ('factor_add', 'factor_remove')",
    )
    .await
}

#[tokio::test]
async fn each_change_queues_its_notice() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let _mock = GithubMock::start(77, EMAIL).await;
    let (_scene, server) = start_native().await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "ana", EMAIL).await;
    let access = access_of(&base, PASSWORD).await;
    assert!(
        notices(pool, EMAIL).await.is_empty(),
        "a sign-in queued a notice"
    );

    // A rejected change reports nothing.
    let wrong = json!({"currentPassword": NEXT_PASSWORD, "newPassword": LAST_PASSWORD});
    let (status, _) = post(
        &format!("{base}/auth/password/change"),
        Some(&access),
        wrong,
    )
    .await;
    assert_eq!(status, 401);
    assert!(
        notices(pool, EMAIL).await.is_empty(),
        "a rejected change queued a notice"
    );

    change_password(&base, &access, PASSWORD, NEXT_PASSWORD).await;
    assert_eq!(notices(pool, EMAIL).await, ["password_changed"]);

    totp_on_and_off(&base, &access).await;
    assert_eq!(
        notices(pool, EMAIL).await,
        ["password_changed", "totp_enabled", "totp_disabled"]
    );

    // The first GitHub sign-in links the account. The second one only signs in.
    for _ in 0..2 {
        let linked = github_sign_in(&base).await;
        assert_eq!(linked.status, 200);
        assert_eq!(
            notices(pool, EMAIL).await,
            [
                "password_changed",
                "totp_enabled",
                "totp_disabled",
                "github_linked"
            ]
        );
    }

    let started = expect_post(
        &format!("{base}/auth/password/recovery"),
        None,
        json!({"email": EMAIL}),
    )
    .await;
    let code: String =
        sqlx::query_scalar("SELECT args->>'code' FROM jobs WHERE args->>'template' = 'recovery'")
            .fetch_one(pool)
            .await
            .unwrap();
    expect_post(
        &format!("{base}/auth/password/recovery/complete"),
        None,
        json!({
            "id": text(&started, "id"),
            "browserSecret": text(&started, "browserSecret"),
            "code": code,
            "newPassword": LAST_PASSWORD,
        }),
    )
    .await;
    assert_eq!(
        notices(pool, EMAIL).await,
        [
            "password_changed",
            "totp_enabled",
            "totp_disabled",
            "github_linked",
            "password_changed"
        ]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn a_new_oauth_user_gets_no_notice() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let _mock = GithubMock::start(78, "new@x.test").await;
    let (_scene, server) = start_native().await;
    let created = github_sign_in(&http_base(&server)).await;
    assert_eq!(created.status, 200);
    assert_eq!(
        count(server.pool(), "SELECT count(*)::bigint FROM auth_accounts").await,
        1
    );
    assert_eq!(
        count(server.pool(), "SELECT count(*)::bigint FROM jobs").await,
        0
    );
    server.shutdown().await;
}

/// Every change of [`each_change_queues_its_notice`], on a server where no notice can be queued.
async fn changes_go_ahead_without_notices(server: &TestServer, case: &str) {
    let base = http_base(server);
    let pool = server.pool();
    seed_password_user(server, "ana", EMAIL).await;
    let access = access_of(&base, PASSWORD).await;
    let other = access_of(&base, PASSWORD).await;
    let elsewhere = sign_in_from(&base, EMAIL, "Mozilla/5.0 (X11; Linux x86_64) Firefox/132.0").await;
    assert_eq!(elsewhere.status, 200, "{case}: a new device could not sign in");

    change_password(&base, &access, PASSWORD, NEXT_PASSWORD).await;
    assert!(
        server.engine.auth().verify(&access).await.is_ok(),
        "{case}: the current session closed"
    );
    assert!(
        server.engine.auth().verify(&other).await.is_err(),
        "{case}: the other session stayed open"
    );
    assert_eq!(
        sign_in(&base, EMAIL, PASSWORD).await.status,
        401,
        "{case}: the old password still signs in"
    );

    totp_on_and_off(&base, &access).await;
    let linked = github_sign_in(&base).await;
    assert_eq!(linked.status, 200, "{case}");
    assert_eq!(factor_events(server).await, 3, "{case}");
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_accounts").await,
        1,
        "{case}"
    );
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM jobs").await,
        0,
        "{case}"
    );
}

#[tokio::test]
async fn a_notice_that_cannot_be_queued_does_not_block_the_change() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let _mock = GithubMock::start(79, EMAIL).await;
    let methods: &[&str] = &["password", "totp", "github"];
    let without_send = |edit: fn(&mut Value)| {
        let mut value: Value = serde_json::from_str(&config(Some(methods))).unwrap();
        edit(&mut value["native"]);
        value.to_string()
    };

    // `code` is required, so `{ email, template }` does not validate.
    let strict = r#"
internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), code: v.string() },
  handler: async () => null,
});
"#;
    let scene = Scene::write_source(&config(Some(methods)), strict);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    changes_go_ahead_without_notices(&server, "arguments rejected").await;
    server.shutdown().await;

    let unset = without_send(|native| {
        native.as_object_mut().unwrap().remove("sendEmail");
    });
    let scene = Scene::write_source(&unset, strict);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    changes_go_ahead_without_notices(&server, "not configured").await;
    server.shutdown().await;

    let missing = without_send(|native| native["sendEmail"] = json!("email:notRegistered"));
    let scene = Scene::write_source(&missing, strict);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    changes_go_ahead_without_notices(&server, "not registered").await;
    server.shutdown().await;

    // The INSERT itself fails. Outside a savepoint it would abort the transaction of the change.
    let (_scene, server) = start_native().await;
    for sql in [
        "CREATE FUNCTION refuse_job() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'no jobs in this test'; END $$",
        "CREATE TRIGGER refuse_job BEFORE INSERT ON jobs FOR EACH ROW EXECUTE FUNCTION refuse_job()",
    ] {
        sqlx::query(sql).execute(server.pool()).await.unwrap();
    }
    changes_go_ahead_without_notices(&server, "database error").await;
    server.shutdown().await;
}
