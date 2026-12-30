//! Failed sign-ins reach the alert webhook as a count, and as nothing else.
//! Separate binary: the count is a metric of the whole process, and any failed sign-in of another
//! test would add to it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "it_auth/support.rs"]
mod support;

use serde_json::{Value, json};
use support::*;
use vitral::alerts;
use vitral::clock::ManualClock;
use vitral::harness::{self, TestServer};

#[tokio::test]
async fn failed_sign_ins_fire_once_and_carry_no_personal_data() {
    const WRONG: &str = "wrong-password-marker";
    let inbox: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = inbox.clone();
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |body: String| {
            sink.lock().unwrap().push(body);
            async {}
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook = format!("http://{}/hook", listener.local_addr().unwrap());
    let receiver = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut rules = alerts::default_rules();
    let mut overrides = serde_json::Map::new();
    for rule in &rules {
        overrides.insert(rule.id.into(), json!({"enabled": false}));
    }
    overrides.insert("auth_sign_in_failures".into(), json!({"threshold": 4}));
    alerts::apply_overrides(&mut rules, &Value::Object(overrides).to_string()).unwrap();

    let every = Duration::from_secs(1);
    let alerts = alerts::Config {
        interval: every,
        repeat_secs: 3600.0,
        rules,
        notify: alerts::Notify {
            log: true,
            webhook: Some(hook),
            webhook_secret: None,
            email_to: Vec::new(),
            email_from: String::new(),
            email_url: None,
            email_token: None,
        },
        deployment: None,
        db_cores: None,
        backup_file: None,
        shared: None,
    };
    let clock = Arc::new(ManualClock::new());
    let scene = Scene::write(&config(Some(&["password"])));
    let server = TestServer::start_alerts(&scene.path, settings(), alerts, clock.clone())
        .await
        .unwrap();
    let base = http_base(&server);
    seed_password_user(&server, "usr_marker", "ana.marker@x.test").await;
    // Let it take its first snapshot: what happened before that is not judged.
    harness::turn(&clock, every).await;

    // Good sign-ins and failures up to the threshold say nothing.
    for _ in 0..2 {
        assert_eq!(
            sign_in(&base, "ana.marker@x.test", PASSWORD).await.status,
            200
        );
    }
    for email in [
        "ana.marker@x.test",
        "nobody.marker@x.test",
        "ana.marker@x.test",
        "nobody.marker@x.test",
    ] {
        assert_eq!(sign_in(&base, email, WRONG).await.status, 401);
    }
    for _ in 0..2 {
        harness::turn(&clock, every).await;
    }
    assert!(
        inbox.lock().unwrap().is_empty(),
        "it fired at the threshold"
    );

    // One more and it fires.
    assert_eq!(sign_in(&base, "ana.marker@x.test", WRONG).await.status, 401);
    // The round ends once the webhook is answered.
    harness::turn(&clock, every).await;
    assert_eq!(inbox.lock().unwrap().len(), 1, "no alert");
    // More failures while it is firing do not send another one.
    for _ in 0..3 {
        sign_in(&base, "other.marker@x.test", WRONG).await;
    }
    for _ in 0..2 {
        harness::turn(&clock, every).await;
    }
    let bodies = inbox.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1, "it repeated the alert");
    let payload: Value = serde_json::from_str(&bodies[0]).unwrap();
    let alerts = payload["alerts"].as_array().unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0]["rule"], "auth_sign_in_failures");
    assert_eq!(alerts[0]["status"], "firing");
    assert_eq!(alerts[0]["severity"], "warning");
    assert_eq!(alerts[0]["value"], json!(5.0));
    assert_eq!(alerts[0]["threshold"], json!(4.0));
    assert!(alerts[0].get("tenant").is_none_or(Value::is_null));
    for private in ["marker", "@", "127.0.0.1", PASSWORD, WRONG, "usr_"] {
        assert!(
            !bodies[0].contains(private),
            "the alert carries personal data"
        );
    }
    receiver.abort();
    server.shutdown().await;
}
