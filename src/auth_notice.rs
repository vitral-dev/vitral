//! Security notices by email: the password changed, a factor was added or removed, an OAuth
//! provider was linked to an existing account, or someone signed in from a new device.
//!
//! A notice is best effort. It is a `jobs` row for the app's `sendEmail`, inserted in the
//! transaction of the change it reports, so it goes out only if that change commits. It runs in
//! a savepoint: when it cannot be queued (no `sendEmail`, arguments it does not accept, a quota,
//! a database error) the reason is logged and the change goes ahead.
//!
//! The arguments are `email` and `template`, as in `sign_up_notice`, plus `device` (the coarse
//! summary) in `new_device`. There is never a code, a token, or a link, and the log line has
//! neither the address nor the user id.

use serde_json::{Value, json};
use sqlx::Acquire;

use crate::auth_device::Device;
use crate::registry::{self, Kind};
use crate::subscribe::Engine;

const DATABASE: &str = "database error";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    PasswordChanged,
    TotpEnabled,
    TotpDisabled,
    PasskeyAdded,
    PasskeyRemoved,
    GoogleLinked,
    GithubLinked,
    ClaudeLinked,
    NewDevice(Device),
}

impl Notice {
    /// The `template` argument `sendEmail` receives.
    pub(crate) const fn template(self) -> &'static str {
        match self {
            Self::PasswordChanged => "password_changed",
            Self::TotpEnabled => "totp_enabled",
            Self::TotpDisabled => "totp_disabled",
            Self::PasskeyAdded => "passkey_added",
            Self::PasskeyRemoved => "passkey_removed",
            Self::GoogleLinked => "google_linked",
            Self::GithubLinked => "github_linked",
            Self::ClaudeLinked => "claude_linked",
            Self::NewDevice(_) => "new_device",
        }
    }

    fn args(self, email: &str) -> Value {
        let mut args = json!({ "email": email, "template": self.template() });
        if let Self::NewDevice(device) = self {
            args["device"] = Value::String(device.to_string());
        }
        args
    }
}

/// What [`queue`] left in the transaction. The job counts against the quota only once the
/// transaction commits: call [`Queued::committed`] then, and drop it otherwise.
#[must_use = "call committed() after the transaction commits"]
pub(crate) struct Queued(Option<String>);

impl Queued {
    pub(crate) fn committed(self) {
        if let Some(tenant) = self.0 {
            crate::quota::jobs_committed(std::slice::from_ref(&tenant));
        }
    }
}

/// Queues `notice` for the user's verified email inside `tx`. It never fails the caller.
pub(crate) async fn queue(
    engine: &Engine,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    notice: Notice,
) -> Queued {
    match try_queue(engine, tx, user_id, notice).await {
        Ok(tenant) => Queued(Some(tenant)),
        Err(reason) => {
            eprintln!(
                "vitral: auth notice: {} was not queued: {reason}",
                notice.template()
            );
            Queued(None)
        }
    }
}

async fn try_queue(
    engine: &Engine,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    notice: Notice,
) -> Result<String, &'static str> {
    let name = engine
        .auth()
        .send_email_callback()
        .ok_or("sendEmail is not configured")?;
    let func = engine
        .registered_func(name)
        .map_err(|_| "registry lock poisoned")?
        .ok_or("sendEmail is not registered")?;
    if !func.internal || func.kind != Kind::Action || func.http {
        return Err("sendEmail is not an internalAction");
    }
    // Without the savepoint, a statement that fails here would abort the whole transaction.
    let mut savepoint = tx.begin().await.map_err(|_| DATABASE)?;
    match insert(&mut savepoint, name, &func, user_id, notice).await {
        Ok(tenant) => {
            savepoint.commit().await.map_err(|_| DATABASE)?;
            Ok(tenant)
        }
        Err(reason) => {
            savepoint.rollback().await.map_err(|_| DATABASE)?;
            Err(reason)
        }
    }
}

async fn insert(
    conn: &mut sqlx::PgConnection,
    name: &str,
    func: &registry::Func,
    user_id: &str,
    notice: Notice,
) -> Result<String, &'static str> {
    let email: Option<String> = sqlx::query_scalar(
        "SELECT email FROM auth_verified_emails WHERE user_id = $1 ORDER BY email LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| DATABASE)?;
    let email = email.ok_or("the user has no verified email")?;
    let args = notice.args(&email);
    // The validator's message is not logged: it can come from the app's schema.
    registry::validate_args(&func.args, &args)
        .map_err(|_| "sendEmail does not accept the arguments")?;
    let tenant = crate::tenants::tenant_of(&args, None).to_string();
    let usage = crate::tenants::usage(&tenant);
    crate::quota::job_check(&usage, &tenant, 0).map_err(|_| "job quota reached")?;
    crate::auth_email::insert_email_job(conn, name, &args)
        .await
        .map_err(|_| DATABASE)?;
    Ok(tenant)
}
