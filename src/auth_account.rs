//! `GET /auth/account`: what the signed-in user may read about their own account. Read-only, and
//! only facts the engine stores: no password hash, no secret, no credential, no provider id.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;

use crate::auth_http::{allowed_origin, error, finish, json_ok, open_native};
use crate::subscribe::Engine;

/// The summary as it goes out. The field names are the contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct AccountSummary {
    pub user_id: String,
    /// The verified address. With several, the last one verified.
    pub email: Option<String>,
    pub email_verified: bool,
    pub has_password: bool,
    /// Only an active factor counts. A pending enrollment does not.
    pub totp_enabled: bool,
    pub passkey_count: i64,
    /// Linked OAuth providers, sorted, each one once.
    pub providers: Vec<String>,
}

pub async fn account(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = match allowed_origin(&engine, request.headers()) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    let bearer = match open_native(&engine, request.headers()).await {
        Ok(bearer) => bearer,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let response = match summary(engine.pool(), &bearer.user).await {
        Ok(summary) => json_ok(json!(summary)),
        Err(_) => {
            eprintln!("vitral: auth account: database error");
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    };
    finish(origin.as_deref(), response)
}

/// One statement, so every field is of the same snapshot.
async fn summary(pool: &PgPool, user_id: &str) -> sqlx::Result<AccountSummary> {
    sqlx::query_as(
        "SELECT u.id AS user_id, e.email, e.email IS NOT NULL AS email_verified, \
            EXISTS (SELECT 1 FROM auth_passwords WHERE user_id = u.id) AS has_password, \
            EXISTS (SELECT 1 FROM auth_totp WHERE user_id = u.id AND status = 'active') AS totp_enabled, \
            (SELECT count(*) FROM auth_passkeys WHERE user_id = u.id) AS passkey_count, \
            ARRAY(SELECT DISTINCT provider FROM auth_accounts WHERE user_id = u.id ORDER BY provider) AS providers \
         FROM (SELECT $1::text AS id) u \
         LEFT JOIN LATERAL (SELECT email FROM auth_verified_emails WHERE user_id = u.id \
            ORDER BY verified_at DESC, email LIMIT 1) e ON true",
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
}
