//! Hot reload of the scene code for development.
//!
//! An engine boots its scenes from one of two sources (`VITRAL_SCENES_SOURCE`):
//!
//! - `dir` (the default): `script::load_dir(SCENES_DIR)` at boot, as always. The code changes only
//!   with a restart. `POST /admin/deploy` answers 409.
//! - `push`: the scene JS comes from the latest row of `scene_bundles`, or is empty when there is
//!   none. `POST /admin/deploy` validates a new bundle in a separate registry, reconciles search,
//!   indexes, read-only SQL views and crons, and swaps the code and the registry without a restart.
//!   Open subscriptions re-run with the new code.
//!
//! Push mode is for development only: index reconciliation drops what the new code no longer
//! declares and rebuilds what changed (`indexes.rs`), with no plan or confirmation. Production keeps
//! `SCENES_DIR` and a restart until a safe production deploy exists.
//!
//! `auth.config.json` and `limits.json` still load from `SCENES_DIR` at boot only, in both modes.
//!
//! A deploy is a list of units (`{"units": [{"name": "app", "js": "<bundle>"}]}`), and the stored
//! artifact is that list (`scene_bundles.units`). For now exactly one unit is accepted, the
//! project's own scenes (`app`); components are later. The list shape is fixed now so that adding
//! units does not mean migrating stored bundles or a CLI already in use.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::registry::Registry;
use crate::subscribe::Engine;

/// Environment variable that picks the scenes source.
pub const SOURCE_VAR: &str = "VITRAL_SCENES_SOURCE";

/// Largest scene bundle `POST /admin/deploy` accepts, in bytes of JS.
pub const MAX_BUNDLE_BYTES: usize = 2 * 1024 * 1024;

/// Largest request body for `POST /admin/deploy`. Larger than `MAX_BUNDLE_BYTES` because the JS
/// travels as a JSON string and escapes grow it.
pub const MAX_DEPLOY_BODY_BYTES: u64 = 8 * 1024 * 1024;

/// Bundles kept in `scene_bundles`. Older rows are deleted when a new one is stored.
pub const BUNDLE_HISTORY: i64 = 50;

/// Where an engine gets its scene code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScenesSource {
    /// `SCENES_DIR`, loaded once at boot. The default.
    #[default]
    Dir,
    /// The latest bundle pushed with `POST /admin/deploy` (development only).
    Push,
}

impl ScenesSource {
    /// `VITRAL_SCENES_SOURCE`: unset or empty is `dir`; `push` opts in. Anything else is an error.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(SOURCE_VAR) {
            Ok(text) => Self::parse(&text),
            Err(std::env::VarError::NotPresent) => Ok(Self::Dir),
            Err(_) => Err(format!("{SOURCE_VAR} is not valid text (use dir or push)")),
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        match text.trim() {
            "" | "dir" => Ok(Self::Dir),
            "push" => Ok(Self::Push),
            other => Err(format!("{SOURCE_VAR}={other:?} is not valid: use dir or push")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::Push => "push",
        }
    }
}

/// SHA-256 of `text`, lowercase hex.
pub fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// The name of the project's own unit: the scenes the developer CLI bundles. The only unit this
/// engine accepts today.
pub const APP_UNIT: &str = "app";

/// One unit of a deploy: a name and its scene script (an IIFE that registers at runtime).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    pub js: String,
}

/// The units of a deploy, as `POST /admin/deploy` and `POST /admin/codegen` receive them and as
/// `scene_bundles.units` stores them. A value of this type always holds exactly one unit, `app`
/// (`Units::parse` rejects anything else): components are not supported yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Units(Vec<Unit>);

/// Why a units list was rejected. `code` is the `code` of the 400 answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitsError {
    pub code: &'static str,
    pub message: String,
}

impl UnitsError {
    fn bad(message: impl Into<String>) -> Self {
        Self { code: "bad_request", message: message.into() }
    }

    fn unsupported(message: impl Into<String>) -> Self {
        Self { code: "components_unsupported", message: message.into() }
    }
}

/// The request shape, for error messages.
const UNITS_SHAPE: &str = r#"{"units": [{"name": "app", "js": "<bundle>"}]}"#;

impl Units {
    /// The single `app` unit with `js`.
    pub fn app(js: impl Into<String>) -> Self {
        Self(vec![Unit { name: APP_UNIT.to_string(), js: js.into() }])
    }

    pub fn list(&self) -> &[Unit] {
        &self.0
    }

    /// The `app` unit's script: the live scene JS.
    pub fn app_js(&self) -> &str {
        // `parse` and `app` guarantee the one unit is `app`.
        self.0.first().map(|unit| unit.js.as_str()).unwrap_or("")
    }

    pub fn into_app_js(self) -> String {
        self.0.into_iter().next().map(|unit| unit.js).unwrap_or_default()
    }

    /// Validates a units list (the `units` of a request body or of a stored row). Rules today:
    /// a JSON array of exactly one object with string `name` and `js`, and that name is
    /// `app`. Other properties of a unit are ignored (room for a package, version or manifest
    /// later) and are not kept.
    pub fn parse(value: &Value) -> Result<Self, UnitsError> {
        let Value::Array(items) = value else {
            return Err(UnitsError::bad(format!("\"units\" must be an array: expected {UNITS_SHAPE}")));
        };
        if items.is_empty() {
            return Err(UnitsError::bad(format!(
                "\"units\" is empty: send exactly one unit named \"{APP_UNIT}\", {UNITS_SHAPE}"
            )));
        }
        let mut units = Vec::with_capacity(items.len());
        for (at, item) in items.iter().enumerate() {
            let Value::Object(map) = item else {
                return Err(UnitsError::bad(format!("units[{at}] must be an object with \"name\" and \"js\"")));
            };
            let Some(Value::String(name)) = map.get("name") else {
                return Err(UnitsError::bad(format!("units[{at}].name must be a string")));
            };
            let Some(Value::String(js)) = map.get("js") else {
                return Err(UnitsError::bad(format!("units[{at}].js must be a string")));
            };
            units.push(Unit { name: name.clone(), js: js.clone() });
        }
        if let Some(other) = units.iter().find(|unit| unit.name != APP_UNIT) {
            return Err(UnitsError::unsupported(format!(
                "unit {:?}: components are not supported yet; only the \"{APP_UNIT}\" unit is accepted",
                other.name
            )));
        }
        if units.len() > 1 {
            return Err(UnitsError::unsupported(format!(
                "{} units sent: only one unit, \"{APP_UNIT}\", is accepted for now (components are not supported yet)",
                units.len()
            )));
        }
        Ok(Self(units))
    }

    /// The JSON stored in `scene_bundles.units`: `[{"name": …, "js": …}, …]`.
    pub fn to_json(&self) -> Value {
        Value::Array(self.0.iter().map(|unit| json!({ "name": unit.name, "js": unit.js })).collect())
    }

    /// The canonical encoding the bundle hash is taken over. Compact JSON (no whitespace) of the
    /// array of units in list order; each unit is an object with exactly the keys `js` and `name`,
    /// in that (lexicographic) order; strings are escaped as `serde_json` writes them, which for
    /// any valid UTF-8 text is what `JSON.stringify` writes too. For the app unit alone:
    /// `[{"js":"<bundle>","name":"app"}]`. Built by hand so it does not depend on how a
    /// `serde_json::Map` orders keys.
    pub fn canonical(&self) -> String {
        let text = |value: &str| serde_json::to_string(value).unwrap_or_default();
        let items: Vec<String> = self
            .0
            .iter()
            .map(|unit| format!("{{\"js\":{},\"name\":{}}}", text(&unit.js), text(&unit.name)))
            .collect();
        format!("[{}]", items.join(","))
    }

    /// SHA-256 (lowercase hex) of `canonical()`: the bundle hash. It covers every unit, so a
    /// second unit changes it even when the app JS does not.
    pub fn sha256(&self) -> String {
        sha256_hex(&self.canonical())
    }
}

/// Reads the units of a `POST /admin/deploy` or `POST /admin/codegen` body. A top-level `js` body
/// `{"js": "<bundle>"}` is refused with a message that names the new shape; there is no fallback.
pub fn parse_request(body: &[u8]) -> Result<Units, UnitsError> {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else {
        return Err(UnitsError::bad(format!("invalid JSON: expected {UNITS_SHAPE}")));
    };
    match map.get("units") {
        Some(units) => Units::parse(units),
        None if map.contains_key("js") => Err(UnitsError::bad(format!(
            "the {{\"js\": ...}} body is no longer accepted: send the bundle as a list of units, {UNITS_SHAPE}"
        ))),
        None => Err(UnitsError::bad(format!("missing \"units\": expected {UNITS_SHAPE}"))),
    }
}

/// A stored bundle.
pub struct Bundle {
    pub id: i64,
    /// The `sha256` column as stored. Rows written before `units` existed hash the JS alone.
    pub sha256: String,
    /// The stored units. A row without `units` (written before the column existed) is the single
    /// `app` unit with its `js`. `Err` if the stored list does not pass `Units::parse` (for
    /// example a list with components, written by a newer engine).
    pub units: Result<Units, String>,
    pub applied_at: DateTime<Utc>,
}

/// A `scene_bundles` row: id, sha256, js, units, applied_at.
type BundleRow = (i64, String, String, Option<Value>, DateTime<Utc>);

/// The latest applied bundle, if any.
pub async fn latest(pool: &PgPool) -> Result<Option<Bundle>, String> {
    let row: Option<BundleRow> = sqlx::query_as(
        "SELECT id, sha256, js, units, applied_at FROM scene_bundles ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|err| format!("scene_bundles: {err}"))?;
    Ok(row.map(|(id, sha256, js, units, applied_at)| {
        let units = match units {
            None => Ok(Units::app(js)),
            Some(stored) => Units::parse(&stored).map_err(|err| format!("stored units: {}", err.message)),
        };
        Bundle { id, sha256, units, applied_at }
    }))
}

/// Stores a bundle that passed validation and reconciliation, and prunes old history. `Engine::deploy`
/// calls it right before the swap, which cannot fail: a crash between the two boots from this
/// bundle through the normal boot path. `units` holds the list; `js` keeps the app unit's script.
pub(crate) async fn store(pool: &PgPool, sha256: &str, units: &Units) -> Result<(i64, DateTime<Utc>), String> {
    let e = |err: sqlx::Error| format!("scene_bundles: {err}");
    let mut tx = pool.begin().await.map_err(e)?;
    let (id, applied_at): (i64, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO scene_bundles (sha256, js, units) VALUES ($1, $2, $3) RETURNING id, applied_at",
    )
    .bind(sha256)
    .bind(units.app_js())
    .bind(units.to_json())
    .fetch_one(&mut *tx)
    .await
    .map_err(e)?;
    sqlx::query(
        "DELETE FROM scene_bundles WHERE id NOT IN \
         (SELECT id FROM scene_bundles ORDER BY id DESC LIMIT $1)",
    )
    .bind(BUNDLE_HISTORY)
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    tx.commit().await.map_err(e)?;
    Ok((id, applied_at))
}

/// Why a deploy did not apply. Only `Store` happens after anything changed in the database;
/// `Reconcile` may leave search rows or index entries partially reconciled for the new code
/// while the old code keeps running (development only; the next deploy reconciles again).
#[derive(Debug)]
pub enum DeployError {
    /// The engine runs in `dir` mode.
    PushRequired,
    /// Another deploy is running in this process.
    InProgress,
    /// The JS exceeds `MAX_BUNDLE_BYTES`.
    TooLarge(usize),
    /// Evaluation, registration, `access` or cron validation failed. Nothing changed.
    Invalid(String),
    /// Search or index reconciliation failed. The old code still runs.
    Reconcile(String),
    /// The bundle could not be stored. The old code still runs.
    Store(String),
}

impl DeployError {
    pub fn message(&self) -> String {
        match self {
            Self::PushRequired => format!(
                "deploy requires push mode: start the engine with {SOURCE_VAR}=push (development only)"
            ),
            Self::InProgress => "another deploy is in progress".into(),
            Self::TooLarge(len) => {
                format!("bundle too large: {len} bytes (limit {MAX_BUNDLE_BYTES})")
            }
            Self::Invalid(err) => err.clone(),
            Self::Reconcile(err) => format!("reconcile failed: {err}"),
            Self::Store(err) => format!("could not store the bundle: {err}"),
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::PushRequired => "push_mode_required",
            Self::InProgress => "deploy_in_progress",
            Self::TooLarge(_) => "bundle_too_large",
            Self::Invalid(_) => "invalid_bundle",
            Self::Reconcile(_) => "reconcile_failed",
            Self::Store(_) => "store_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::PushRequired | Self::InProgress => StatusCode::CONFLICT,
            Self::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Invalid(_) | Self::Reconcile(_) => StatusCode::BAD_REQUEST,
            Self::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// A failed attempt worth showing in `GET /admin/functions`. A refused one (wrong mode,
    /// another deploy running) is not.
    fn is_attempt(&self) -> bool {
        !matches!(self, Self::PushRequired | Self::InProgress)
    }
}

/// What a successful deploy applied.
pub struct Applied {
    pub sha256: String,
    pub applied_at: DateTime<Utc>,
    /// The registry now live (for the codegen texts and the function list).
    pub registry: Registry,
    /// Steps after the swap that failed without undoing it (read-only SQL views, cron table).
    pub warnings: Vec<String>,
}

#[derive(Clone)]
struct LastError {
    message: String,
    sha256: String,
    at: DateTime<Utc>,
}

#[derive(Clone)]
struct Status {
    /// SHA-256 of the live units (`Units::sha256`).
    sha256: String,
    /// When the live bundle was applied (push mode). `None` in dir mode and for an empty registry.
    applied_at: Option<DateTime<Utc>>,
    last_error: Option<LastError>,
}

/// Deploy state of one engine: source, the live bundle, the last failure, and whether a deploy runs.
pub struct Tracker {
    source: ScenesSource,
    busy: AtomicBool,
    status: std::sync::Mutex<Status>,
}

/// Held while a deploy runs; releases the busy flag on drop (also on error or cancel).
pub(crate) struct Running<'a>(&'a AtomicBool);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Tracker {
    /// `sha256` is the hash of the live units (`Units::sha256`).
    pub(crate) fn new(
        source: ScenesSource,
        sha256: String,
        applied_at: Option<DateTime<Utc>>,
        boot_error: Option<String>,
    ) -> Self {
        let last_error = boot_error.map(|message| LastError {
            message,
            sha256: String::new(),
            at: Utc::now(),
        });
        Self {
            source,
            busy: AtomicBool::new(false),
            status: std::sync::Mutex::new(Status { sha256, applied_at, last_error }),
        }
    }

    pub fn source(&self) -> ScenesSource {
        self.source
    }

    pub fn in_progress(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// One deploy at a time per process. `None` if one already runs.
    pub(crate) fn begin(&self) -> Option<Running<'_>> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Running(&self.busy))
    }

    pub(crate) fn note_applied(&self, sha256: &str, applied_at: DateTime<Utc>) {
        let mut status = self.status.lock().unwrap_or_else(|err| err.into_inner());
        status.sha256 = sha256.to_string();
        status.applied_at = Some(applied_at);
        status.last_error = None;
    }

    pub(crate) fn note_failed(&self, sha256: &str, err: &DeployError) {
        if !err.is_attempt() {
            return;
        }
        let mut status = self.status.lock().unwrap_or_else(|err| err.into_inner());
        status.last_error = Some(LastError {
            message: err.message(),
            sha256: sha256.to_string(),
            at: Utc::now(),
        });
    }

    fn snapshot(&self) -> Status {
        self.status.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    /// The deploy fields of `GET /admin/functions`.
    pub fn status_json(&self) -> Value {
        let status = self.snapshot();
        let last_error = status.last_error.map(|err| {
            // A boot failure has no pushed bundle to name.
            let sha256 = Some(err.sha256).filter(|sha| !sha.is_empty());
            json!({ "message": err.message, "sha256": sha256, "at": err.at.to_rfc3339() })
        });
        json!({
            "source": self.source.as_str(),
            "sha256": status.sha256,
            "appliedAt": status.applied_at.map(|at| at.to_rfc3339()),
            "deployInProgress": self.in_progress(),
            "lastError": last_error,
        })
    }
}

/// The live registry as a list: name, owning unit (always `app` for now), kind, visibility
/// (`public`, `internal` or `http`) and the declared `access` mode (`null` if none).
pub fn functions_json(registry: &Registry) -> Value {
    let functions: Vec<Value> = registry
        .funcs()
        .map(|(name, func)| {
            let visibility = if func.http || name.starts_with("http:") {
                "http"
            } else if func.internal {
                "internal"
            } else {
                "public"
            };
            json!({
                "name": name,
                "unit": APP_UNIT,
                "kind": func.kind.as_str(),
                "visibility": visibility,
                "access": func.access.as_ref().map(|access| access.label()),
            })
        })
        .collect();
    let tables: Vec<&String> = registry.tables().map(|(name, _)| name).collect();
    json!({ "functions": functions, "tables": tables })
}

fn fail(status: StatusCode, code: &str, message: &str) -> Response {
    let mut res = (status, Json(json!({ "error": message, "code": code }))).into_response();
    no_store(&mut res);
    res
}

fn no_store(res: &mut Response) {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
}

/// Reads the body up to `MAX_DEPLOY_BODY_BYTES`.
async fn read_body(headers: &HeaderMap, body: Body) -> Result<Vec<u8>, Box<Response>> {
    use futures_util::StreamExt;
    let too_large = || {
        Box::new(fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "bundle_too_large",
            &format!("request body too large (limit {MAX_DEPLOY_BODY_BYTES} bytes)"),
        ))
    };
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && len > MAX_DEPLOY_BODY_BYTES
    {
        return Err(too_large());
    }
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|_| Box::new(fail(StatusCode::BAD_REQUEST, "bad_request", "invalid body")))?;
        if (buf.len() as u64).saturating_add(chunk.len() as u64) > MAX_DEPLOY_BODY_BYTES {
            return Err(too_large());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// The checks `POST /admin/deploy` and `POST /admin/codegen` share, in order: admin token, not
/// from a browser, push mode, body size, and the units list (`parse_request`). Returns the units
/// or the response.
async fn bundle_request(engine: &Engine, headers: &HeaderMap, body: Body) -> Result<Units, Box<Response>> {
    crate::admin::allowed(headers)?;
    // Both run scene code: a request that looks like it comes from a browser is refused, like
    // `/api/*` with a server key.
    if crate::http_api::is_browser(headers) {
        return Err(Box::new(fail(StatusCode::FORBIDDEN, "forbidden", "not available from a browser")));
    }
    if engine.scenes_source() != ScenesSource::Push {
        let err = DeployError::PushRequired;
        return Err(Box::new(fail(err.status(), err.code(), &err.message())));
    }
    let bytes = read_body(headers, body).await?;
    parse_request(&bytes).map_err(|err| Box::new(fail(StatusCode::BAD_REQUEST, err.code, &err.message)))
}

/// `dataModel` and `api` (the texts `vitral codegen` writes) plus the function list of `registry`.
pub fn registry_json(registry: &Registry) -> Value {
    let mut body = json!({
        "dataModel": crate::codegen::data_model(registry),
        "api": crate::codegen::api(registry),
    });
    if let (Value::Object(out), Value::Object(listed)) = (&mut body, functions_json(registry)) {
        out.extend(listed);
    }
    body
}

fn merged(mut head: Value, tail: Value) -> Value {
    if let (Value::Object(out), Value::Object(rest)) = (&mut head, tail) {
        out.extend(rest);
    }
    head
}

fn ok_json(body: Value) -> Response {
    let mut res = Json(body).into_response();
    no_store(&mut res);
    res
}

/// `POST /admin/deploy` with `{"units": [{"name": "app", "js": "<scene bundle>"}]}`. Admin token
/// only, never from a browser. Push mode only (development). See the module docs and
/// `docs/operations/admin.md`.
pub async fn http_deploy(State(engine): State<Arc<Engine>>, headers: HeaderMap, body: Body) -> Response {
    let units = match bundle_request(&engine, &headers, body).await {
        Ok(units) => units,
        Err(res) => return *res,
    };
    // In a task of its own, like `admin::export`: hyper drops this handler's future when the
    // client goes away (Ctrl-C, a timeout, a watcher that aborts on the next save). Awaited inline,
    // that would cancel the deploy halfway: mid-reconcile, after `store` but before the swap, or
    // after the swap but before the status is noted. The task always runs to the end; `Running`
    // still frees the busy flag when it finishes.
    let task_engine = engine.clone();
    let job = tokio::spawn(async move { task_engine.deploy(units).await });
    let out = match job.await {
        Ok(out) => out,
        Err(err) => {
            eprintln!("vitral: deploy: the deploy task failed: {err}");
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", "internal error");
        }
    };
    match out {
        Ok(applied) => ok_json(merged(
            json!({
                "sha256": applied.sha256,
                "appliedAt": applied.applied_at.to_rfc3339(),
                "warnings": applied.warnings,
            }),
            registry_json(&applied.registry),
        )),
        Err(err) => {
            if matches!(err, DeployError::Store(_)) {
                eprintln!("vitral: deploy: {}", err.message());
            }
            fail(err.status(), err.code(), &err.message())
        }
    }
}

/// `POST /admin/codegen` with the same body as `POST /admin/deploy`: a dry run of it for the types. Same auth, browser rule, push-mode rule, limits and error shape. It evaluates the
/// bundle in a registry of its own and answers with what a successful deploy would (`sha256`,
/// `dataModel`, `api`, `warnings`, `functions`, `tables`; no `appliedAt`), but stores nothing,
/// swaps nothing, pauses no writes, reconciles no index and leaves `GET /admin/functions` as it was.
pub async fn http_codegen(State(engine): State<Arc<Engine>>, headers: HeaderMap, body: Body) -> Response {
    let units = match bundle_request(&engine, &headers, body).await {
        Ok(units) => units,
        Err(res) => return *res,
    };
    match engine.codegen(&units).await {
        Ok(registry) => ok_json(merged(
            json!({ "sha256": units.sha256(), "warnings": [] }),
            registry_json(&registry),
        )),
        Err(err) => fail(err.status(), err.code(), &err.message()),
    }
}

/// `GET /admin/functions`: the live registry and the deploy status (source, live bundle hash,
/// when it was applied, whether a deploy runs now, and the last failure), plus `dataModel` and
/// `api` generated from the live registry.
pub async fn http_functions(State(engine): State<Arc<Engine>>, headers: HeaderMap) -> Response {
    if let Err(res) = crate::admin::allowed(&headers) {
        return *res;
    }
    ok_json(merged(engine.deploy_status(), registry_json(&engine.registry_snapshot())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_parses_dir_by_default_and_push_on_request() {
        assert_eq!(ScenesSource::parse("").unwrap(), ScenesSource::Dir);
        assert_eq!(ScenesSource::parse("dir").unwrap(), ScenesSource::Dir);
        assert_eq!(ScenesSource::parse(" push ").unwrap(), ScenesSource::Push);
        let err = ScenesSource::parse("watch").unwrap_err();
        assert!(err.contains(SOURCE_VAR) && err.contains("watch"), "{err}");
    }

    #[test]
    fn sha256_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn the_app_unit_is_accepted_and_extra_unit_properties_are_ignored() {
        let body = json!({ "units": [{ "name": "app", "js": "x();", "version": "1.0.0" }] });
        let units = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(units, Units::app("x();"));
        assert_eq!(units.app_js(), "x();");
        assert_eq!(units.to_json(), json!([{ "name": "app", "js": "x();" }]));
    }

    #[test]
    fn the_old_js_body_is_rejected_and_names_the_units_shape() {
        let err = parse_request(br#"{"js": "x();"}"#).unwrap_err();
        assert_eq!(err.code, "bad_request");
        assert!(err.message.contains("\"units\"") && err.message.contains("no longer accepted"), "{}", err.message);
        for body in [&b"not json"[..], b"[]", b"{}", br#"{"code": 1}"#] {
            let err = parse_request(body).unwrap_err();
            assert_eq!(err.code, "bad_request");
            assert!(err.message.contains("units"), "{}", err.message);
        }
    }

    #[test]
    fn malformed_units_are_bad_requests() {
        for units in [
            json!("app"),
            json!({ "name": "app", "js": "x();" }),
            json!([]),
            json!(["x();"]),
            json!([{ "js": "x();" }]),
            json!([{ "name": "app" }]),
            json!([{ "name": 1, "js": "x();" }]),
            json!([{ "name": "app", "js": null }]),
        ] {
            let err = Units::parse(&units).unwrap_err();
            assert_eq!(err.code, "bad_request", "{units}: {}", err.message);
        }
    }

    #[test]
    fn components_are_not_supported_yet() {
        let err = Units::parse(&json!([{ "name": "auth", "js": "x();" }])).unwrap_err();
        assert_eq!(err.code, "components_unsupported");
        assert!(err.message.contains("\"auth\"") && err.message.contains("not supported yet"), "{}", err.message);
        let two = json!([{ "name": "app", "js": "x();" }, { "name": "auth", "js": "y();" }]);
        assert_eq!(Units::parse(&two).unwrap_err().code, "components_unsupported");
        let twice = json!([{ "name": "app", "js": "x();" }, { "name": "app", "js": "y();" }]);
        let err = Units::parse(&twice).unwrap_err();
        assert_eq!(err.code, "components_unsupported");
        assert!(err.message.contains("only one unit"), "{}", err.message);
    }

    #[test]
    fn the_bundle_hash_covers_the_canonical_units_list() {
        let units = Units::app("q(\"a\");\n\u{1}ñ/");
        assert_eq!(units.canonical(), "[{\"js\":\"q(\\\"a\\\");\\n\\u0001ñ/\",\"name\":\"app\"}]");
        assert_eq!(units.sha256(), sha256_hex(&units.canonical()));
        assert_ne!(units.sha256(), sha256_hex(units.app_js()));
        // A second unit changes the hash even with the same app JS.
        let mut two = units.clone();
        two.0.push(Unit { name: "auth".into(), js: String::new() });
        assert_ne!(two.sha256(), units.sha256());
    }

    #[test]
    fn a_refused_deploy_does_not_count_as_the_last_error() {
        let tracker = Tracker::new(ScenesSource::Push, Units::app("").sha256(), None, None);
        tracker.note_failed("abc", &DeployError::InProgress);
        assert!(tracker.status_json()["lastError"].is_null());
        tracker.note_failed("abc", &DeployError::Invalid("boom".into()));
        assert_eq!(tracker.status_json()["lastError"]["message"], "boom");
        tracker.note_applied("def", Utc::now());
        assert!(tracker.status_json()["lastError"].is_null());
        assert_eq!(tracker.status_json()["sha256"], "def");
    }

    #[test]
    fn one_deploy_at_a_time() {
        let tracker = Tracker::new(ScenesSource::Push, Units::app("").sha256(), None, None);
        let first = tracker.begin().expect("first");
        assert!(tracker.in_progress());
        assert!(tracker.begin().is_none());
        drop(first);
        assert!(!tracker.in_progress());
        assert!(tracker.begin().is_some());
    }
}
