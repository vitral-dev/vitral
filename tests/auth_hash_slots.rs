//! A Better Auth hash signs in and moves to argon2id, and no password hash is left in flight.
//! Separate binary: `hashes_in_flight` counts the whole process, sign-ins of other tests included.
//! Never prints passwords.

use std::path::PathBuf;

use serde_json::Value;

#[path = "it_auth/support.rs"]
mod support;

use support::{http_base, key_settings, sign_in, start_with};

fn error_text(body: &Value) -> &str {
    body.get("error")
        .or_else(|| body.get("errorMessage"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

async fn phc_of(pool: &sqlx::PgPool, user_id: &str) -> String {
    sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A Better Auth hash (`salt:key`, scrypt N=2^14 r=16 p=1, salt = hex text, NFKC)
/// verifies on sign-in and is rewritten to argon2id. The vector lives in the fixture.
#[tokio::test]
async fn better_auth_hash_signs_in_and_moves_to_argon2id() {
    let (_scene, server) = start_with(Some(&["password"]), key_settings()).await;
    let base = http_base(&server);
    let pool = server.pool();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/auth_import/better_auth_scrypt.json");
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for (n, vector) in fixture["vectors"].as_array().unwrap().iter().enumerate() {
        let password = vector["password"].as_str().unwrap();
        let hash = vector["hash"].as_str().unwrap();
        let phc = vitral::auth_password::better_auth_to_phc(hash).unwrap();
        assert!(phc.starts_with("$scrypt$ln=14,r=16,p=1$"));
        let user_id = format!("ba-user-{n}");
        let email = format!("ba{n}@x.test");
        sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ($1, $2)")
            .bind(&user_id)
            .bind(&phc)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ($1, $2)")
            .bind(&email)
            .bind(&user_id)
            .execute(pool)
            .await
            .unwrap();
        let wrong = sign_in(&base, &email, "some-other-password").await;
        assert_eq!(wrong.status, 401, "{}", error_text(&wrong.body));
        assert_eq!(
            phc_of(pool, &user_id).await,
            phc,
            "a failure does not rewrite"
        );
        if let Some(normalized) = vector["normalized"].as_str() {
            // The NFKC form also signs in: it is the one Better Auth hashed.
            assert_ne!(normalized, password);
            let ok = sign_in(&base, &email, normalized).await;
            assert_eq!(ok.status, 200, "{}", error_text(&ok.body));
            sqlx::query("UPDATE auth_passwords SET phc = $2 WHERE user_id = $1")
                .bind(&user_id)
                .bind(&phc)
                .execute(pool)
                .await
                .unwrap();
        }
        let ok = sign_in(&base, &email, password).await;
        assert_eq!(ok.status, 200, "{}", error_text(&ok.body));
        let stored = phc_of(pool, &user_id).await;
        assert!(
            stored.starts_with("$argon2id$v=19$"),
            "did not move to argon2id"
        );
        // The rehash is of the password as typed: the same one signs in again.
        let again = sign_in(&base, &email, password).await;
        assert_eq!(again.status, 200, "{}", error_text(&again.body));
    }
    assert_eq!(vitral::auth_password::hashes_in_flight(), 0);
    server.shutdown().await;
}
