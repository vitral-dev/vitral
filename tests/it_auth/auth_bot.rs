//! Bot protection on sign-up and recovery, against a local HTTP verifier.
//! Never prints tokens, passwords or codes.
#![allow(clippy::await_holding_lock)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::support;

use serde_json::{Value, json};
use support::*;
use vitral::auth::AuthConfig;
use vitral::auth_config::AuthAdminConfig;
use vitral::auth_limits::TrustedProxy;
use vitral::harness::TestServer;

const SECRET: &str = "bot-secret-for-tests-0123456789";
const GOOD: &str = "good-bot-token";
const SECRET_VAR: &str = "VITRAL_BOT_PROTECTION_SECRET";

/// The fields of one request to the verifier.
type Form = Vec<(String, String)>;

/// What the verifier does with the next requests.
#[derive(Clone)]
enum Mood {
    /// `siteverify`: `GOOD` with the right secret passes once per token; anything else does not.
    Honest,
    Answer(u16, String),
    Redirect(String),
    Silent,
}

struct Verifier {
    url: String,
    mood: Arc<Mutex<Mood>>,
    /// The form fields of every request, in order.
    seen: Arc<Mutex<Vec<Form>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Verifier {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Verifier {
    async fn start() -> Self {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        let mood = Arc::new(Mutex::new(Mood::Honest));
        let seen: Arc<Mutex<Vec<Form>>> = Arc::default();
        let (mood_in, seen_in) = (mood.clone(), seen.clone());
        let app = axum::Router::new().route(
            "/siteverify",
            axum::routing::post(move |headers: axum::http::HeaderMap, body: String| {
                let (mood, seen) = (mood_in.clone(), seen_in.clone());
                async move {
                    assert_eq!(headers["content-type"], "application/x-www-form-urlencoded");
                    let fields: Form =
                        form_urlencoded::parse(body.as_bytes()).into_owned().collect();
                    let field = |name: &str| fields.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
                    let spent = seen.lock().unwrap().iter().flatten().any(|(key, value)| key == "response" && value == GOOD);
                    let answer = if field("secret").as_deref() != Some(SECRET) {
                        json!({"success": false, "error-codes": ["invalid-input-secret"]})
                    } else if field("response").as_deref() != Some(GOOD) {
                        json!({"success": false, "error-codes": ["invalid-input-response"]})
                    } else if spent {
                        json!({"success": false, "error-codes": ["timeout-or-duplicate"]})
                    } else {
                        json!({"success": true, "hostname": "app.test"})
                    };
                    seen.lock().unwrap().push(fields);
                    let mood = mood.lock().unwrap().clone();
                    match mood {
                        Mood::Honest => answer.to_string().into_response(),
                        Mood::Answer(status, text) => (StatusCode::from_u16(status).unwrap(), text).into_response(),
                        Mood::Redirect(to) => (StatusCode::TEMPORARY_REDIRECT, [("location", to)]).into_response(),
                        Mood::Silent => {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            answer.to_string().into_response()
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/siteverify", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { url, mood, seen, task }
    }

    fn set(&self, mood: Mood) {
        *self.mood.lock().unwrap() = mood;
    }

    /// Forgets the requests (a spent token is good again) and returns them.
    fn take(&self) -> Vec<Form> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

fn bot_scene(bot: Value) -> Scene {
    let mut value: Value = serde_json::from_str(&config(Some(&["password"]))).unwrap();
    value["native"]["botProtection"] = bot;
    Scene::write(&value.to_string())
}

async fn start_with_bot(bot: Value) -> (Scene, TestServer) {
    let scene = bot_scene(bot);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    (scene, server)
}

async fn call(base: &str, path: &str, body: Value, headers: &[(&str, &str)]) -> Reply {
    send("POST", &format!("{base}{path}"), None, Some(body.to_string().into_bytes()), headers).await
}

const SIGN_UP: &str = "/auth/password/sign-up";
const RECOVERY: &str = "/auth/password/recovery";

fn body_for(path: &str, email: &str, token: Option<Value>) -> Value {
    let mut body = json!({"email": email});
    if path == SIGN_UP {
        body["password"] = json!(PASSWORD);
    }
    if let Some(token) = token {
        body["botToken"] = token;
    }
    body
}

/// Traces that a request got past the check: a challenge or an email.
async fn effects(server: &TestServer) -> i64 {
    count(server.pool(), "SELECT (SELECT count(*) FROM auth_challenges) + (SELECT count(*) FROM jobs)").await
}

async fn bucket_rows(server: &TestServer, kind: &str) -> i64 {
    count(
        server.pool(),
        &format!("SELECT count(*) FROM auth_rate_limits WHERE subject_kind = '{kind}' AND scope IN ('sign_up', 'recovery')"),
    )
    .await
}

fn assert_error(reply: &Reply, status: u16, text: &str) {
    assert_eq!(reply.status, status, "{}", reply.text);
    assert_eq!(reply.body, json!({"error": text}));
    assert!(!reply.dump().contains(SECRET), "the secret came out");
}

#[tokio::test]
async fn off_by_default() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    // The variable alone does not turn it on.
    set_var(SECRET_VAR, SECRET);
    let (_scene, server) = start(Some(&["password"])).await;
    let base = http_base(&server);
    seed_password_user(&server, "usr_a", "ana@x.test").await;
    for (path, email) in [(SIGN_UP, "new@x.test"), (RECOVERY, "ana@x.test")] {
        for token in [None, Some(json!("whatever"))] {
            let reply = call(&base, path, body_for(path, email, token), &[]).await;
            assert_eq!(reply.status, 200, "{path}: {}", reply.text);
            assert!(reply.body["id"].is_string() && reply.body["browserSecret"].is_string());
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn on_it_asks_for_a_valid_token_in_sign_up_and_recovery() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    set_var(SECRET_VAR, SECRET);
    let verifier = Verifier::start().await;
    let (_scene, server) = start_with_bot(json!({"verifyUrl": verifier.url})).await;
    let base = http_base(&server);
    seed_password_user(&server, "usr_a", "ana@x.test").await;

    for path in [SIGN_UP, RECOVERY] {
        // The same answer for an account that exists and one that does not.
        for email in ["ana@x.test", "nobody@x.test"] {
            for missing in [None, Some(Value::Null), Some(json!(""))] {
                let reply = call(&base, path, body_for(path, email, missing), &[]).await;
                assert_error(&reply, 400, "bot check required");
            }
            assert!(verifier.take().is_empty(), "nothing to ask the verifier");
            let reply = call(&base, path, body_for(path, email, Some(json!("forged"))), &[]).await;
            assert_error(&reply, 403, "bot check failed");
            let reply = call(&base, path, body_for(path, email, Some(json!(["x"]))), &[]).await;
            assert_error(&reply, 403, "bot check failed");
            assert_eq!(verifier.take().len(), 1);
        }
    }
    assert_eq!(effects(&server).await, 0, "a rejected request left something behind");
    // A failed check costs its IP, never the budget of the email it names.
    assert_eq!(bucket_rows(&server, "account").await, 0);
    assert_eq!(bucket_rows(&server, "ip").await, 2);
    // This test made all of them from one address.
    sqlx::query("DELETE FROM auth_rate_limits").execute(server.pool()).await.unwrap();

    for (path, email) in [(SIGN_UP, "new@x.test"), (RECOVERY, "ana@x.test")] {
        let reply = call(&base, path, body_for(path, email, Some(json!(GOOD))), &[]).await;
        assert_eq!(reply.status, 200, "{path}: {}", reply.text);
        assert!(reply.body["id"].is_string());
        // The verifier says a token is used up: the engine repeats it.
        let again = call(&base, path, body_for(path, email, Some(json!(GOOD))), &[]).await;
        assert_error(&again, 403, "bot check failed");
        for form in verifier.take() {
            // Without a trusted proxy the engine does not know the client's address and sends none.
            assert_eq!(form, [("secret".to_string(), SECRET.to_string()), ("response".to_string(), GOOD.to_string())]);
        }
    }
    assert_eq!(bucket_rows(&server, "account").await, 2);

    // The other routes ask for nothing.
    assert_eq!(sign_in(&base, "ana@x.test", PASSWORD).await.status, 200);
    assert!(verifier.take().is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn it_fails_closed() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    set_var(SECRET_VAR, SECRET);
    let verifier = Verifier::start().await;
    let elsewhere = Verifier::start().await;
    let (_scene, server) = start_with_bot(json!({"verifyUrl": verifier.url})).await;
    let base = http_base(&server);
    let ok = json!({"success": true}).to_string();
    let moods = [
        Mood::Answer(500, ok.clone()),
        Mood::Answer(404, String::new()),
        Mood::Answer(200, "<html>".into()),
        Mood::Answer(200, "{}".into()),
        Mood::Answer(200, format!("{ok}{}", " ".repeat(70 * 1024))),
        Mood::Redirect(elsewhere.url.clone()),
        Mood::Silent,
    ];
    for (n, mood) in moods.into_iter().enumerate() {
        let silent = matches!(mood, Mood::Silent);
        verifier.set(mood);
        let path = if n % 2 == 0 { SIGN_UP } else { RECOVERY };
        let started = Instant::now();
        let reply = call(&base, path, body_for(path, "ana@x.test", Some(json!(GOOD))), &[]).await;
        assert_error(&reply, 503, "bot check unavailable");
        assert!(started.elapsed() < Duration::from_secs(6), "case {n} waited too long");
        assert!(!silent || started.elapsed() >= Duration::from_secs(2), "it did not wait for the verifier");
    }
    assert!(elsewhere.take().is_empty(), "the secret followed a redirect");
    assert_eq!(effects(&server).await, 0);
    server.shutdown().await;

    // A verifier that does not accept the secret, no secret at all, and nobody listening. The
    // secret is read at startup: one engine per value.
    verifier.set(Mood::Honest);
    verifier.take();
    for (secret, path, asked) in [
        (Some("another-secret"), SIGN_UP, 1),
        (Some(""), RECOVERY, 0),
        (Some("  "), RECOVERY, 0),
        (None, SIGN_UP, 0),
    ] {
        match secret {
            Some(secret) => set_var(SECRET_VAR, secret),
            None => remove_var(SECRET_VAR),
        }
        let (_scene, server) = start_with_bot(json!({"verifyUrl": verifier.url})).await;
        let base = http_base(&server);
        let reply = call(&base, path, body_for(path, "ana@x.test", Some(json!(GOOD))), &[]).await;
        assert_error(&reply, 503, "bot check unavailable");
        assert_eq!(verifier.take().len(), asked, "{secret:?}");
        assert_eq!(effects(&server).await, 0);
        server.shutdown().await;
    }

    set_var(SECRET_VAR, SECRET);
    let (_scene, server) = start_with_bot(json!({"verifyUrl": "http://127.0.0.1:1/siteverify"})).await;
    let base = http_base(&server);
    let reply = call(&base, SIGN_UP, body_for(SIGN_UP, "ana@x.test", Some(json!(GOOD))), &[]).await;
    assert_error(&reply, 503, "bot check unavailable");
    server.shutdown().await;
}

#[tokio::test]
async fn the_client_ip_goes_out_only_from_a_trusted_proxy() {
    let _env = env_lock().lock().await;
    // Explicit settings: this test does not touch the environment.
    let settings = |trusted_proxy: TrustedProxy| AuthAdminConfig {
        master_key: vitral::envvars::parse_key(TEST_MASTER_KEY).map(Some),
        bot_secret: Some(SECRET.into()),
        trusted_proxy,
        ..Default::default()
    };
    let verifier = Verifier::start().await;
    let remote_ip = |forms: Vec<Form>| {
        assert_eq!(forms.len(), 1);
        forms[0].iter().find(|(key, _)| key == "remoteip").map(|(_, value)| value.clone())
    };
    let forwarded = &[("x-forwarded-for", "6.6.6.6, 198.51.100.9")][..];

    let scene = bot_scene(json!({"verifyUrl": verifier.url}));
    let server = TestServer::start_with_config(&scene.path, false, settings(TrustedProxy::none())).await.unwrap();
    let base = http_base(&server);
    let reply = call(&base, SIGN_UP, body_for(SIGN_UP, "ana@x.test", Some(json!(GOOD))), forwarded).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(remote_ip(verifier.take()), None, "a header from anyone is not an address");
    server.shutdown().await;

    let proxy = TrustedProxy::parse("127.0.0.1", "x-forwarded-for").unwrap();
    let server = TestServer::start_with_config(&scene.path, false, settings(proxy)).await.unwrap();
    let base = http_base(&server);
    let reply = call(&base, SIGN_UP, body_for(SIGN_UP, "ana@x.test", Some(json!(GOOD))), forwarded).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(remote_ip(verifier.take()).as_deref(), Some("198.51.100.9"));
    let reply = call(&base, SIGN_UP, body_for(SIGN_UP, "eva@x.test", Some(json!(GOOD))), &[]).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(remote_ip(verifier.take()), None, "the proxy's own address is not the client's");
    server.shutdown().await;
}

#[test]
fn the_config_is_checked_at_startup() {
    let parse = |bot: Value| {
        AuthConfig::parse(&json!({"native": {"applicationID": "app", "botProtection": bot}}).to_string())
            .map(|cfg| cfg.bot_protection().is_some())
    };
    assert_eq!(parse(json!({})), Ok(true), "Turnstile");
    assert_eq!(parse(Value::Null), Ok(false));
    assert_eq!(parse(json!({"verifyUrl": "https://bots.example/verify"})), Ok(true));
    assert_eq!(parse(json!({"verifyUrl": "http://127.0.0.1:9000/verify"})), Ok(true));
    for bad in [
        json!({"verifyUrl": "http://bots.example/verify"}),
        json!({"verifyUrl": "https://user:pass@bots.example/verify"}),
        json!({"verifyUrl": "ftp://bots.example"}),
        json!({"verifyUrl": ""}),
        json!({"secret": "never-here"}),
        json!({"secretEnv": "VITRAL_MASTER_KEY"}),
        json!(true),
    ] {
        let err = parse(bad.clone()).unwrap_err();
        assert!(!err.contains("never-here") && !err.contains("user:pass"), "{err}");
    }
    let off = AuthConfig::parse(r#"{"native":{"applicationID":"app"}}"#).unwrap();
    assert!(off.bot_protection().is_none());
}
