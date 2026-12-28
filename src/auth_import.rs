//! User import. v1 format: JSONL, a header
//! `{"format":"vitral-auth-import","version":1}` and one record per line. This is a contract:
//! see `docs/operations/auth-import.md`.
//!
//! Each record is a transaction. A user that already exists and already has everything the
//! record brings is `unchanged`; any other difference is `conflict`. Nothing is overwritten. No
//! `createUser`: the app migrates its rows with the same ids. Dry-run runs the same code and
//! ends each record with `ROLLBACK`, with no audit.
//!
//! The report does not include emails, hashes, secrets, or the text of a line.

use std::collections::HashSet;
use std::time::Instant;

use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::auth_audit::Event;
use crate::auth_password::{self, PasswordErr};

/// First line of the file.
pub const FORMAT: &str = "vitral-auth-import";
pub const VERSION: u64 = 1;
/// Maximum length of a line, in bytes.
pub const MAX_LINE_BYTES: usize = 16 * 1024;
/// Records per run.
pub const MAX_RECORDS: usize = 100_000;
/// Maximum size of the CLI file.
pub const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Entries in `problems`.
pub const MAX_PROBLEMS: usize = 1000;
pub const MAX_EMAILS: usize = 5;
pub const MAX_ACCOUNTS: usize = 4;
/// Bytes of the decoded TOTP secret.
pub const TOTP_SECRET_MIN: usize = 10;
pub const TOTP_SECRET_MAX: usize = 64;

/// Postgres session lock: one import at a time in the database (per schema).
const RUN_LOCK_CLASS: i32 = 7_243_009;
const RETRIES: usize = 3;

/// Stable codes for `problems[].reason`.
pub const REASONS: &[&str] = &[
    "bad_json",
    "unknown_field",
    "bad_user_id",
    "bad_email",
    "bad_hash",
    "hash_over_cap",
    "bad_provider",
    "bad_account_id",
    "totp_params",
    "bad_totp_secret",
    "master_key_missing",
    "password_without_verified_email",
    "no_method",
    "duplicate_in_file",
    "email_taken",
    "account_taken",
    "user_exists_differs",
    "line_too_long",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub dry_run: bool,
}

/// Who runs the import, for the audit. `meta` carries `actor` (and `key_id` if it is a `vak_`).
#[derive(Debug, Clone)]
pub struct Actor {
    via: &'static str,
    meta: Map<String, Value>,
}

impl Actor {
    pub fn cli() -> Self {
        let mut meta = Map::new();
        meta.insert("actor".into(), json!("cli"));
        Self { via: "cli", meta }
    }

    pub fn http(meta: Map<String, Value>) -> Self {
        Self { via: "http", meta }
    }
}

/// An error for the whole file or the whole run. A bad record is not this: it goes in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportErr {
    /// The header is not the v1 header. Nothing was processed.
    UnsupportedFormat,
    /// More than [`MAX_RECORDS`] records. Nothing was processed.
    TooManyRecords,
    /// Another import holds the lock.
    Running,
    /// The database failed before the first record. An audit that fails at the end is not this: the
    /// report comes out with `auditWritten: false`.
    Internal,
}

impl ImportErr {
    pub fn message(&self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "unsupported format",
            Self::TooManyRecords => "more than 100000 records",
            Self::Running => "an import is already running",
            Self::Internal => "internal error",
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "unsupported_format",
            Self::TooManyRecords => "too_many_records",
            Self::Running => "import_running",
            Self::Internal => "internal",
        }
    }

    pub(crate) fn response(&self) -> Response {
        let status = match self {
            Self::UnsupportedFormat | Self::TooManyRecords => StatusCode::BAD_REQUEST,
            Self::Running => StatusCode::CONFLICT,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        crate::auth_admin::fail(status, self.code(), self.message())
    }
}

impl std::fmt::Display for ImportErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Totals {
    pub records: u64,
    pub created: u64,
    pub unchanged: u64,
    pub conflict: u64,
    pub invalid: u64,
}

/// Factors of the `created` records (in a dry-run, the ones that would be created).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Factors {
    pub password: u64,
    pub password_scrypt: u64,
    pub verified_email: u64,
    pub google: u64,
    pub github: u64,
    /// Omitted when 0: a report without Claude accounts reads the same as before the field existed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub claude: u64,
    pub totp: u64,
    pub disabled: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Problem {
    pub line: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    pub outcome: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Report {
    /// Report version. Currently 1.
    pub format: u64,
    pub dry_run: bool,
    pub aborted: bool,
    /// Only with `aborted`: the line that could not be applied. The following lines were not attempted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_line: Option<u64>,
    pub totals: Totals,
    pub factors: Factors,
    pub problems: Vec<Problem>,
    pub problems_truncated: bool,
    pub elapsed_ms: u64,
    /// `false` only if the run (not a dry-run) could not write its `import` row to the audit.
    /// The records were already committed. With `true` the field is omitted: the usual report.
    #[serde(default = "audit_default", skip_serializing_if = "audit_ok")]
    pub audit_written: bool,
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

fn audit_default() -> bool {
    true
}

fn audit_ok(written: &bool) -> bool {
    *written
}

/// CLI exit code when the records were committed, there was no `conflict` or `invalid`, and the
/// run's audit was not written.
pub const EXIT_AUDIT_NOT_WRITTEN: i32 = 4;

impl Report {
    /// Precedence 1 > 3 > 4 > 0: 1 if the run was aborted, 3 if there is a `conflict` or `invalid`
    /// (even if the audit failed), 4 ([`EXIT_AUDIT_NOT_WRITTEN`]) if only the run's audit
    /// failed, 0 if clean. A 1 or a 3 does not say whether the audit was written: that is `auditWritten`.
    pub fn exit_code(&self) -> i32 {
        if self.aborted {
            1
        } else if self.totals.conflict > 0 || self.totals.invalid > 0 {
            3
        } else if !self.audit_written {
            EXIT_AUDIT_NOT_WRITTEN
        } else {
            0
        }
    }

    /// One line for stderr. No ids.
    pub fn summary(&self) -> String {
        format!(
            "{}records {}: created {}, unchanged {}, conflict {}, invalid {}{}",
            if self.dry_run { "dry-run: " } else { "" },
            self.totals.records,
            self.totals.created,
            self.totals.unchanged,
            self.totals.conflict,
            self.totals.invalid,
            if self.aborted { " (aborted)" } else { "" },
        )
    }

    fn problem(&mut self, line: u64, user_id: Option<&str>, outcome: Outcome, reason: &'static str) {
        match outcome {
            Outcome::Conflict => self.totals.conflict += 1,
            Outcome::Invalid => self.totals.invalid += 1,
        }
        if self.problems.len() >= MAX_PROBLEMS {
            self.problems_truncated = true;
            return;
        }
        // A userId with `@` is left out: the report carries no addresses. The rule is
        // `auth_admin::user_id_hidden`, the same one used by the admin responses.
        let user_id = user_id.filter(|id| !crate::auth_admin::user_id_hidden(id)).map(str::to_string);
        self.problems.push(Problem {
            line,
            user_id,
            outcome: outcome.as_str().into(),
            reason: reason.into(),
        });
    }
}

#[derive(Debug, Clone, Copy)]
enum Outcome {
    Conflict,
    Invalid,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Conflict => "conflict",
            Self::Invalid => "invalid",
        }
    }
}

/// A record that has already been validated. `Debug` shows neither the PHC nor the secret.
struct Record {
    line: u64,
    user_id: String,
    emails: Vec<String>,
    phc: Option<String>,
    accounts: Vec<(String, String)>,
    totp_secret: Option<String>,
    disabled: bool,
}

impl std::fmt::Debug for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Record")
            .field("line", &self.line)
            .field("emails", &self.emails.len())
            .field("password", &self.phc.is_some())
            .field("accounts", &self.accounts.len())
            .field("totp", &self.totp_secret.is_some())
            .finish()
    }
}

/// Why a record did not pass. `user_id` goes into the report if it could be read and is valid.
struct Rejected {
    user_id: Option<String>,
    reason: &'static str,
}

fn reject(user_id: Option<&str>, reason: &'static str) -> Rejected {
    Rejected { user_id: user_id.map(str::to_string), reason }
}

const TOP_KEYS: &[&str] = &["userId", "verifiedEmails", "password", "accounts", "totp", "disabled"];
const PASSWORD_KEYS: &[&str] = &["format", "hash"];
const ACCOUNT_KEYS: &[&str] = &["provider", "providerAccountId"];
const TOTP_KEYS: &[&str] = &["secretBase32", "digits", "period", "algorithm"];

fn keys_ok(map: &Map<String, Value>, known: &[&str]) -> bool {
    map.keys().all(|key| known.contains(&key.as_str()))
}

/// Validates a line without touching the database. Same result in dry-run and live.
fn parse_record(line_no: u64, text: &str, has_master: bool) -> Result<Record, Rejected> {
    if text.len() > MAX_LINE_BYTES {
        return Err(reject(None, "line_too_long"));
    }
    let Ok(Value::Object(top)) = serde_json::from_str::<Value>(text) else {
        return Err(reject(None, "bad_json"));
    };
    // `userId` is read first so the problem can cite it.
    let user_id = match top.get("userId") {
        Some(Value::String(id)) if crate::auth_session::valid_user(id) => id.clone(),
        _ => {
            let reason = if keys_ok(&top, TOP_KEYS) { "bad_user_id" } else { "unknown_field" };
            return Err(reject(None, reason));
        }
    };
    let uid = Some(user_id.as_str());
    let nested_ok = |key: &str, known: &[&str]| match top.get(key) {
        Some(Value::Object(map)) => keys_ok(map, known),
        Some(Value::Array(items)) => items.iter().all(|item| match item {
            Value::Object(map) => keys_ok(map, known),
            _ => true,
        }),
        _ => true,
    };
    if !keys_ok(&top, TOP_KEYS)
        || !nested_ok("password", PASSWORD_KEYS)
        || !nested_ok("accounts", ACCOUNT_KEYS)
        || !nested_ok("totp", TOTP_KEYS)
    {
        return Err(reject(uid, "unknown_field"));
    }
    let mut emails = Vec::new();
    match top.get("verifiedEmails") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) if items.len() <= MAX_EMAILS => {
            for item in items {
                let Value::String(raw) = item else {
                    return Err(reject(uid, "bad_email"));
                };
                let email = crate::auth_flow::normalize_email(raw).map_err(|_| reject(uid, "bad_email"))?;
                emails.push(email);
            }
        }
        Some(_) => return Err(reject(uid, "bad_email")),
    }
    let phc = match top.get("password") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let format = map.get("format").and_then(Value::as_str);
            let Some(hash) = map.get("hash").and_then(Value::as_str) else {
                return Err(reject(uid, "bad_hash"));
            };
            let converted = match format {
                Some("phc") => auth_password::check_import_phc(hash).map(|_| hash.to_string()),
                Some("better-auth-scrypt") => auth_password::better_auth_to_phc(hash),
                _ => return Err(reject(uid, "bad_hash")),
            };
            match converted {
                Ok(phc) => Some(phc),
                Err(PasswordErr::Unsupported) => return Err(reject(uid, "hash_over_cap")),
                Err(_) => return Err(reject(uid, "bad_hash")),
            }
        }
        Some(_) => return Err(reject(uid, "bad_hash")),
    };
    let mut accounts = Vec::new();
    match top.get("accounts") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) if items.len() <= MAX_ACCOUNTS => {
            for item in items {
                let Value::Object(map) = item else {
                    return Err(reject(uid, "bad_provider"));
                };
                let provider = match map.get("provider").and_then(Value::as_str) {
                    Some(name @ ("google" | "github" | "claude")) => name.to_string(),
                    _ => return Err(reject(uid, "bad_provider")),
                };
                let Some(id) = map.get("providerAccountId").and_then(Value::as_str) else {
                    return Err(reject(uid, "bad_account_id"));
                };
                // GitHub is the numeric `id` as text (what the OAuth callback stores).
                let github_ok = provider != "github" || id.bytes().all(|byte| byte.is_ascii_digit());
                if !crate::auth_oauth::account_id_ok(id) || !github_ok {
                    return Err(reject(uid, "bad_account_id"));
                }
                accounts.push((provider, id.to_string()));
            }
        }
        Some(_) => return Err(reject(uid, "bad_provider")),
    }
    let totp_secret = match top.get("totp") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            let digits = map.get("digits").map(|value| value.as_u64() == Some(6)).unwrap_or(true);
            let period = map.get("period").map(|value| value.as_u64() == Some(30)).unwrap_or(true);
            let algorithm = map.get("algorithm").map(|value| value.as_str() == Some("SHA1")).unwrap_or(true);
            if !digits || !period || !algorithm {
                return Err(reject(uid, "totp_params"));
            }
            let Some(raw) = map.get("secretBase32").and_then(Value::as_str) else {
                return Err(reject(uid, "bad_totp_secret"));
            };
            let trimmed = raw.trim_end_matches('=');
            let Some(bytes) = crate::auth_totp::base32_decode(trimmed) else {
                return Err(reject(uid, "bad_totp_secret"));
            };
            if !(TOTP_SECRET_MIN..=TOTP_SECRET_MAX).contains(&bytes.len()) {
                return Err(reject(uid, "bad_totp_secret"));
            }
            if !has_master {
                return Err(reject(uid, "master_key_missing"));
            }
            // The canonical form (uppercase, no padding), the same one enrollment stores.
            Some(crate::auth_totp::base32_encode(&bytes))
        }
        Some(_) => return Err(reject(uid, "totp_params")),
    };
    let disabled = match top.get("disabled") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(reject(uid, "bad_json")),
    };
    // Sign-in finds the user by verified email.
    if phc.is_some() && emails.is_empty() {
        return Err(reject(uid, "password_without_verified_email"));
    }
    if phc.is_none() && accounts.is_empty() && emails.is_empty() {
        return Err(reject(uid, "no_method"));
    }
    Ok(Record {
        line: line_no,
        user_id,
        emails,
        phc,
        accounts,
        totp_secret,
        disabled,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: String,
    version: u64,
}

fn header_ok(line: &[u8]) -> bool {
    match serde_json::from_slice::<Header>(line) {
        Ok(header) => header.format == FORMAT && header.version == VERSION,
        Err(_) => false,
    }
}

/// Runs the import. The header and the record limit are checked before touching the database.
/// `master` is required only if a record includes `totp`.
pub async fn run(
    pool: &PgPool,
    master: Option<[u8; 32]>,
    input: &[u8],
    mode: Mode,
    actor: &Actor,
) -> Result<Report, ImportErr> {
    let started = Instant::now();
    let mut lines = input.split(|byte| *byte == b'\n');
    let Some(header) = lines.next() else {
        return Err(ImportErr::UnsupportedFormat);
    };
    if !header_ok(header) {
        return Err(ImportErr::UnsupportedFormat);
    }
    // Line number (the header is line 1) and text, skipping blank lines.
    let body: Vec<(u64, &[u8])> = lines
        .enumerate()
        .map(|(idx, text)| (idx as u64 + 2, text))
        .filter(|(_, text)| !text.iter().all(u8::is_ascii_whitespace))
        .collect();
    if body.len() > MAX_RECORDS {
        return Err(ImportErr::TooManyRecords);
    }
    let mut conn = pool.acquire().await.map_err(|_| ImportErr::Internal)?;
    // The lock belongs to the session: if the connection is lost, it is released automatically.
    conn.close_on_drop();
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, hashtext(current_schema()))")
        .bind(RUN_LOCK_CLASS)
        .fetch_one(&mut *conn)
        .await
        .map_err(|_| ImportErr::Internal)?;
    if !locked {
        return Err(ImportErr::Running);
    }
    let mut report = run_locked(pool, master, &body, mode, started).await;
    // If the audit fails, the records are already committed: the report is still returned, with
    // `auditWritten: false`. `audit_run` already logged the warning.
    if !mode.dry_run && audit_run(pool, &report, actor).await.is_err() {
        report.audit_written = false;
    }
    let _ = sqlx::query("SELECT pg_advisory_unlock($1, hashtext(current_schema()))")
        .bind(RUN_LOCK_CLASS)
        .execute(&mut *conn)
        .await;
    // The lock's connection does not go back to the pool: closing it releases the lock even if the unlock
    // failed. A cancelled task or a panic also closes it (`close_on_drop`).
    let _ = conn.close().await;
    Ok(report)
}

async fn run_locked(
    pool: &PgPool,
    master: Option<[u8; 32]>,
    body: &[(u64, &[u8])],
    mode: Mode,
    started: Instant,
) -> Report {
    let mut report = Report {
        format: 1,
        dry_run: mode.dry_run,
        aborted: false,
        last_line: None,
        totals: Totals { records: body.len() as u64, ..Totals::default() },
        factors: Factors::default(),
        problems: Vec::new(),
        problems_truncated: false,
        elapsed_ms: 0,
        audit_written: true,
    };
    let mut seen_users: HashSet<String> = HashSet::new();
    let mut seen_emails: HashSet<String> = HashSet::new();
    let mut seen_accounts: HashSet<(String, String)> = HashSet::new();
    for (line_no, raw) in body {
        let record = match std::str::from_utf8(raw) {
            Err(_) => Err(reject(None, "bad_json")),
            Ok(text) => parse_record(*line_no, text, master.is_some()),
        };
        let record = match record {
            Ok(record) => record,
            Err(rejected) => {
                report.problem(*line_no, rejected.user_id.as_deref(), Outcome::Invalid, rejected.reason);
                continue;
            }
        };
        // Duplicates within the file: the second and later occurrences. Same in dry-run and live.
        let mut local_emails = HashSet::new();
        let mut local_accounts = HashSet::new();
        let repeated = seen_users.contains(&record.user_id)
            || record.emails.iter().any(|email| seen_emails.contains(email) || !local_emails.insert(email.clone()))
            || record
                .accounts
                .iter()
                .any(|account| seen_accounts.contains(account) || !local_accounts.insert(account.clone()));
        if repeated {
            report.problem(*line_no, Some(&record.user_id), Outcome::Invalid, "duplicate_in_file");
            continue;
        }
        seen_users.insert(record.user_id.clone());
        seen_emails.extend(record.emails.iter().cloned());
        seen_accounts.extend(record.accounts.iter().cloned());
        match apply_with_retry(pool, master.as_ref(), &record, mode).await {
            Ok(Applied::Created) => {
                report.totals.created += 1;
                count_factors(&mut report.factors, &record);
            }
            Ok(Applied::Unchanged) => report.totals.unchanged += 1,
            Ok(Applied::Conflict(reason)) => {
                report.problem(*line_no, Some(&record.user_id), Outcome::Conflict, reason);
            }
            Err(()) => {
                report.aborted = true;
                report.last_line = Some(*line_no);
                break;
            }
        }
    }
    report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    report
}

fn count_factors(factors: &mut Factors, record: &Record) {
    if let Some(phc) = &record.phc {
        factors.password += 1;
        if phc.starts_with("$scrypt$") {
            factors.password_scrypt += 1;
        }
    }
    if !record.emails.is_empty() {
        factors.verified_email += 1;
    }
    if record.accounts.iter().any(|(provider, _)| provider == "google") {
        factors.google += 1;
    }
    if record.accounts.iter().any(|(provider, _)| provider == "github") {
        factors.github += 1;
    }
    if record.accounts.iter().any(|(provider, _)| provider == "claude") {
        factors.claude += 1;
    }
    if record.totp_secret.is_some() {
        factors.totp += 1;
    }
    if record.disabled {
        factors.disabled += 1;
    }
}

enum Applied {
    Created,
    Unchanged,
    Conflict(&'static str),
}

enum ApplyErr {
    Retry,
    Fatal,
}

fn classify(err: &sqlx::Error) -> ApplyErr {
    match err {
        sqlx::Error::Database(db) if matches!(db.code().as_deref(), Some("40001" | "40P01")) => ApplyErr::Retry,
        _ => ApplyErr::Fatal,
    }
}

async fn apply_with_retry(
    pool: &PgPool,
    master: Option<&[u8; 32]>,
    record: &Record,
    mode: Mode,
) -> Result<Applied, ()> {
    for _ in 0..RETRIES {
        match apply(pool, master, record, mode).await {
            Ok(applied) => return Ok(applied),
            Err(ApplyErr::Retry) => continue,
            Err(ApplyErr::Fatal) => {
                eprintln!("vitral: auth import: line {}: database error", record.line);
                return Err(());
            }
        }
    }
    eprintln!("vitral: auth import: line {}: retries exhausted", record.line);
    Err(())
}

/// One record in its own transaction. Locks: `7243008` on the sorted email and account keys
/// (the OAuth derivation), then `7243006` on the `userId`. The same order
/// as OAuth: no cycle.
async fn apply(pool: &PgPool, master: Option<&[u8; 32]>, record: &Record, mode: Mode) -> Result<Applied, ApplyErr> {
    let mut tx = pool.begin().await.map_err(|err| classify(&err))?;
    let mut keys: Vec<String> = record
        .emails
        .iter()
        .map(|email| crate::auth_oauth::email_lock_key(email))
        .chain(
            record
                .accounts
                .iter()
                .map(|(provider, id)| crate::auth_oauth::account_lock_key(provider, id)),
        )
        .collect();
    keys.sort();
    keys.dedup();
    crate::auth_oauth::lock_keys(&mut tx, &keys).await.map_err(|err| classify(&err))?;
    crate::auth_session::lock_user(&mut tx, &record.user_id)
        .await
        .map_err(|err| classify(&err))?;
    let decided = decide(&mut tx, record).await.map_err(|err| classify(&err))?;
    let outcome = match decided {
        Some(outcome) => outcome,
        None => match insert(&mut tx, master, record).await {
            Ok(()) => Applied::Created,
            Err(err) => match unique_reason(&err) {
                // A live sign-up or OAuth won the race. The whole record is rolled back.
                Some(reason) => {
                    let _ = tx.rollback().await;
                    return Ok(Applied::Conflict(reason));
                }
                None => return Err(classify(&err)),
            },
        },
    };
    if mode.dry_run || !matches!(outcome, Applied::Created) {
        tx.rollback().await.map_err(|err| classify(&err))?;
    } else {
        tx.commit().await.map_err(|err| classify(&err))?;
    }
    Ok(outcome)
}

/// `Some` if the record is not created: an email or account belongs to someone else, or the user already exists.
async fn decide(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, record: &Record) -> Result<Option<Applied>, sqlx::Error> {
    let owners: Vec<(String, String)> =
        sqlx::query_as("SELECT email, user_id FROM auth_verified_emails WHERE email = ANY($1)")
            .bind(&record.emails)
            .fetch_all(&mut **tx)
            .await?;
    if owners.iter().any(|(_, owner)| owner != &record.user_id) {
        return Ok(Some(Applied::Conflict("email_taken")));
    }
    let providers: Vec<String> = record.accounts.iter().map(|(provider, _)| provider.clone()).collect();
    let ids: Vec<String> = record.accounts.iter().map(|(_, id)| id.clone()).collect();
    let linked: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT a.provider, a.provider_account_id, a.user_id FROM auth_accounts a \
         JOIN unnest($1::text[], $2::text[]) AS w(provider, provider_account_id) \
           ON a.provider = w.provider AND a.provider_account_id = w.provider_account_id",
    )
    .bind(&providers)
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    if linked.iter().any(|(_, _, owner)| owner != &record.user_id) {
        return Ok(Some(Applied::Conflict("account_taken")));
    }
    let exists = crate::auth_admin::user_exists(&mut **tx, &record.user_id).await?;
    if !exists {
        return Ok(None);
    }
    // Subset of what is stored: every email and account already belongs to this user, there is a password if
    // the record brings one, and an active TOTP if it brings one. The values (hash, secret) and `disabled`
    // are not compared: a rehash, a password change or an enable is not a conflict.
    let emails_ok = owners.len() == record.emails.len();
    let accounts_ok = linked.len() == record.accounts.len();
    let password_ok = if record.phc.is_some() {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM auth_passwords WHERE user_id = $1)")
            .bind(&record.user_id)
            .fetch_one(&mut **tx)
            .await?
    } else {
        true
    };
    let totp_ok = if record.totp_secret.is_some() {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM auth_totp WHERE user_id = $1 AND status = 'active')",
        )
        .bind(&record.user_id)
        .fetch_one(&mut **tx)
        .await?
    } else {
        true
    };
    if emails_ok && accounts_ok && password_ok && totp_ok {
        Ok(Some(Applied::Unchanged))
    } else {
        Ok(Some(Applied::Conflict("user_exists_differs")))
    }
}

/// Inserts without `ON CONFLICT`. A `23505` is translated by [`unique_reason`].
async fn insert(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    master: Option<&[u8; 32]>,
    record: &Record,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO auth_users (user_id, disabled_at, imported_at) \
         VALUES ($1, CASE WHEN $2 THEN now() END, now())",
    )
    .bind(&record.user_id)
    .bind(record.disabled)
    .execute(&mut **tx)
    .await?;
    if let Some(phc) = &record.phc {
        sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ($1, $2)")
            .bind(&record.user_id)
            .bind(phc)
            .execute(&mut **tx)
            .await?;
    }
    for email in &record.emails {
        sqlx::query("INSERT INTO auth_verified_emails (email, user_id, verified_at) VALUES ($1, $2, now())")
            .bind(email)
            .bind(&record.user_id)
            .execute(&mut **tx)
            .await?;
    }
    for (provider, id) in &record.accounts {
        sqlx::query("INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ($1, $2, $3)")
            .bind(provider)
            .bind(id)
            .bind(&record.user_id)
            .execute(&mut **tx)
            .await?;
    }
    if let Some(secret) = &record.totp_secret {
        // `parse_record` already required the key when there is `totp`.
        let Some(key) = master else {
            return Err(sqlx::Error::Protocol("missing master key".into()));
        };
        let aad = format!("totp:{}", record.user_id);
        let (nonce, ciphertext) = crate::envvars::encrypt(key, &aad, secret)
            .map_err(|_| sqlx::Error::Protocol("could not encrypt".into()))?;
        sqlx::query(
            "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce, last_used_counter, confirmed_at) \
             VALUES ($1, 'active', $2, $3, NULL, now())",
        )
        .bind(&record.user_id)
        .bind(&ciphertext)
        .bind(&nonce)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

fn unique_reason(err: &sqlx::Error) -> Option<&'static str> {
    let sqlx::Error::Database(db) = err else {
        return None;
    };
    if db.code().as_deref() != Some("23505") {
        return None;
    }
    Some(match db.table() {
        Some("auth_verified_emails") => "email_taken",
        Some("auth_accounts") => "account_taken",
        _ => "user_exists_differs",
    })
}

async fn audit_run(pool: &PgPool, report: &Report, actor: &Actor) -> Result<(), ImportErr> {
    let mut meta = actor.meta.clone();
    meta.insert("via".into(), json!(actor.via));
    meta.insert("created".into(), json!(report.totals.created));
    meta.insert("unchanged".into(), json!(report.totals.unchanged));
    meta.insert("conflict".into(), json!(report.totals.conflict));
    meta.insert("invalid".into(), json!(report.totals.invalid));
    if report.aborted {
        meta.insert("aborted".into(), json!(true));
    }
    crate::auth_audit::append(pool, Event::Import, None, None, &Value::Object(meta))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth import: could not write the audit");
            ImportErr::Internal
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Record, &'static str> {
        parse_record(2, text, true).map_err(|rejected| rejected.reason)
    }

    const BA: &str = "00112233445566778899aabbccddeeff:";

    fn ba_hash() -> String {
        format!("{BA}{}", "ab".repeat(64))
    }

    #[test]
    fn header_is_exact() {
        assert!(header_ok(br#"{"format":"vitral-auth-import","version":1}"#));
        assert!(header_ok(b" {\"version\":1,\"format\":\"vitral-auth-import\"} \r"));
        assert!(!header_ok(br#"{"format":"vitral-auth-import","version":2}"#));
        assert!(!header_ok(br#"{"format":"other","version":1}"#));
        assert!(!header_ok(br#"{"format":"vitral-auth-import","version":1,"x":1}"#));
        assert!(!header_ok(b""));
    }

    #[test]
    fn each_validation_reason() {
        let cases: &[(&str, &str)] = &[
            ("not json", "bad_json"),
            ("[1]", "bad_json"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"nickname":"x"}"#, "unknown_field"),
            (r#"{"nickname":"x"}"#, "unknown_field"),
            (r#"{"verifiedEmails":["a@x.com"]}"#, "bad_user_id"),
            (r#"{"userId":"with space","verifiedEmails":["a@x.com"]}"#, "bad_user_id"),
            (r#"{"userId":"u1","verifiedEmails":["not-an-email"]}"#, "bad_email"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com","b@x.com","c@x.com","d@x.com","e@x.com","f@x.com"]}"#, "bad_email"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"password":{"format":"phc","hash":"nothing"}}"#, "bad_hash"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"password":{"format":"md5","hash":"x"}}"#, "bad_hash"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"password":{"format":"phc","hash":"$scrypt$ln=15,r=16,p=1$c29tZXNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaA"}}"#, "hash_over_cap"),
            (r#"{"userId":"u1","accounts":[{"provider":"apple","providerAccountId":"1"}]}"#, "bad_provider"),
            (r#"{"userId":"u1","accounts":[{"provider":"github","providerAccountId":"abc"}]}"#, "bad_account_id"),
            (r#"{"userId":"u1","accounts":[{"provider":"google","providerAccountId":""}]}"#, "bad_account_id"),
            (r#"{"userId":"u1","accounts":[{"provider":"claude","providerAccountId":"with space"}]}"#, "bad_account_id"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"totp":{"secretBase32":"JBSWY3DPEHPK3PXP","digits":8}}"#, "totp_params"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"totp":{"secretBase32":"JBSWY3DPEHPK3PXP","algorithm":"SHA256"}}"#, "totp_params"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"totp":{"secretBase32":"JBSWY3DP"}}"#, "bad_totp_secret"),
            (r#"{"userId":"u1","verifiedEmails":["a@x.com"],"totp":{"secretBase32":"no base32!"}}"#, "bad_totp_secret"),
            (r#"{"userId":"u1"}"#, "no_method"),
            (r#"{"userId":"u1","disabled":"si","verifiedEmails":["a@x.com"]}"#, "bad_json"),
        ];
        for (text, reason) in cases {
            assert_eq!(parse(text).err(), Some(*reason), "{text}");
        }
        let without = format!(r#"{{"userId":"u1","password":{{"format":"better-auth-scrypt","hash":"{}"}}}}"#, ba_hash());
        assert_eq!(parse(&without).err(), Some("password_without_verified_email"));
        let long = format!(r#"{{"userId":"u1","verifiedEmails":["a@x.com"],"pad":"{}"}}"#, "x".repeat(MAX_LINE_BYTES));
        assert_eq!(parse(&long).err(), Some("line_too_long"));
        let totp = r#"{"userId":"u1","verifiedEmails":["a@x.com"],"totp":{"secretBase32":"JBSWY3DPEHPK3PXP"}}"#;
        assert_eq!(parse_record(2, totp, false).err().map(|r| r.reason), Some("master_key_missing"));
        // Every validation reason is in the stable list.
        for (_, reason) in cases {
            assert!(REASONS.contains(reason));
        }
    }

    #[test]
    fn full_record_passes() {
        let text = format!(
            r#"{{"userId":"usr_1","verifiedEmails":["Ana@Example.com"],"password":{{"format":"better-auth-scrypt","hash":"{}"}},"accounts":[{{"provider":"google","providerAccountId":"108"}},{{"provider":"github","providerAccountId":"583231"}},{{"provider":"claude","providerAccountId":"Sub-aB_9"}}],"totp":{{"secretBase32":"jbswy3dpehpk3pxp====","digits":6,"period":30,"algorithm":"SHA1"}},"disabled":true}}"#,
            ba_hash()
        );
        let record = parse(&text).unwrap();
        assert_eq!(record.user_id, "usr_1");
        assert_eq!(record.emails, vec!["ana@example.com".to_string()]);
        assert!(record.phc.as_deref().unwrap().starts_with("$scrypt$ln=14,r=16,p=1$"));
        assert_eq!(record.accounts.len(), 3);
        assert_eq!(record.accounts[2], ("claude".to_string(), "Sub-aB_9".to_string()));
        assert_eq!(record.totp_secret.as_deref(), Some("JBSWY3DPEHPK3PXP"));
        assert!(record.disabled);
        let debug = format!("{record:?}");
        assert!(!debug.contains("scrypt") && !debug.contains("JBSW") && !debug.contains("ana@"), "{debug}");
    }

    #[test]
    fn report_omits_user_id_with_at_sign_and_truncates_at_one_thousand() {
        let mut report = Report {
            format: 1,
            dry_run: true,
            aborted: false,
            last_line: None,
            totals: Totals::default(),
            factors: Factors::default(),
            problems: Vec::new(),
            problems_truncated: false,
            elapsed_ms: 0,
            audit_written: true,
        };
        report.problem(2, Some("ana@x.com"), Outcome::Conflict, "email_taken");
        assert!(report.problems[0].user_id.is_none());
        for n in 0..MAX_PROBLEMS + 5 {
            report.problem(n as u64 + 3, Some("u"), Outcome::Invalid, "bad_json");
        }
        assert_eq!(report.problems.len(), MAX_PROBLEMS);
        assert!(report.problems_truncated);
        assert_eq!(report.totals.invalid, MAX_PROBLEMS as u64 + 5);
        assert_eq!(report.exit_code(), 3);
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("lastLine").is_none());
        assert_eq!(json["format"], 1);
        assert!(json["factors"].get("claude").is_none(), "without Claude accounts the report keeps its old shape");
        assert_eq!(serde_json::from_value::<Report>(json.clone()).unwrap().factors.claude, 0);
        assert!(json.get("auditWritten").is_none(), "with the audit written the field is omitted");
        report.audit_written = false;
        assert_eq!(report.exit_code(), 3, "conflicts are not hidden behind 4");
        assert_eq!(serde_json::to_value(&report).unwrap()["auditWritten"], false);
        report.aborted = true;
        assert_eq!(report.exit_code(), 1, "aborted is still 1");
    }

    #[test]
    fn exit_follows_precedence_one_three_four_zero() {
        let base = Report {
            format: 1,
            dry_run: false,
            aborted: false,
            last_line: None,
            totals: Totals { records: 2, created: 2, ..Totals::default() },
            factors: Factors::default(),
            problems: Vec::new(),
            problems_truncated: false,
            elapsed_ms: 0,
            audit_written: true,
        };
        assert_eq!(base.exit_code(), 0);
        let audit_failed = Report { audit_written: false, ..base.clone() };
        assert_eq!(audit_failed.exit_code(), EXIT_AUDIT_NOT_WRITTEN, "only the audit: 4");
        for totals in [
            Totals { records: 2, created: 1, conflict: 1, ..Totals::default() },
            Totals { records: 2, created: 1, invalid: 1, ..Totals::default() },
        ] {
            let with_problems = Report { totals: totals.clone(), ..base.clone() };
            assert_eq!(with_problems.exit_code(), 3);
            let both = Report { totals, audit_written: false, ..base.clone() };
            assert_eq!(both.exit_code(), 3, "conflict or invalid with the audit down: 3");
            let aborted = Report { aborted: true, last_line: Some(3), ..both };
            assert_eq!(aborted.exit_code(), 1, "aborted: 1");
        }
        let aborted_only = Report { aborted: true, last_line: Some(2), audit_written: false, ..base };
        assert_eq!(aborted_only.exit_code(), 1);
    }
}
