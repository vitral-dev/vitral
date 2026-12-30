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
//! artifact is that list (`scene_bundles.units`). Exactly one unit is the project's own scenes
//! (`app`); the others are components, each with its manifest (`{"name": "<ns>", "js": …,
//! "manifest": {…}, "options"?: {…}}`). Components are evaluated before the app, each in its own
//! block, and the load-time rules of `components.rs` apply (nothing is enforced at run time).
//! `options` is the install configuration of a component (today: `hooks`, the app functions its
//! declared hooks are bound to). It is stored in clear and listed by `GET /admin/components`: it
//! is not for secrets.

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

/// The name of the project's own unit: the scenes the developer CLI bundles. Every other unit is a
/// component (`components.rs`).
pub const APP_UNIT: &str = "app";

/// Largest `"use node"` module a deploy accepts, in bytes. It travels in the same request body as
/// the scene bundle (`MAX_DEPLOY_BODY_BYTES`).
pub const MAX_NODE_BYTES: usize = 4 * 1024 * 1024;

/// The bundled `"use node"` module of the app unit (an ES module, bundled by the CLI for
/// `platform: "node"`) and the actions it exports.
///
/// A request carries only `{"js": "<module>"}`. The engine asks a Node worker what the module
/// exports (`Engine::deploy`, `node::pool::NodePool::analyze`) and keeps the answer in `actions`;
/// what a client says about the exports is not read. The unit is stored as `{"hash", "actions"}`
/// and the module itself once, by hash, in `node_artifacts`, so a boot needs no Node to register
/// the actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeUnit {
    /// SHA-256 of the module's source, lowercase hex.
    pub hash: String,
    /// The module. Empty only for a stored unit whose artifact has not been read back yet (`latest`).
    pub source: String,
    /// What the module exports. Empty until analyzed.
    pub actions: Vec<NodeAction>,
}

/// One export of a `"use node"` module, as the worker reports it: the declaration of a strict
/// `action(...)`, in the same JSON (`args` and `returns` are validators, `access` is the
/// declared access).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeAction {
    pub name: String,
    pub args: Value,
    pub returns: Option<Value>,
    pub access: Option<Value>,
}

impl NodeAction {
    fn to_json(&self) -> Value {
        json!({ "name": self.name, "args": self.args, "returns": self.returns, "access": self.access })
    }

    fn parse(value: &Value) -> Result<Self, String> {
        let name = value.get("name").and_then(Value::as_str).filter(|name| !name.is_empty());
        let args = value.get("args").filter(|args| args.is_object());
        match (name, args) {
            (Some(name), Some(args)) => Ok(Self {
                name: name.to_string(),
                args: args.clone(),
                returns: value.get("returns").filter(|v| !v.is_null()).cloned(),
                access: value.get("access").filter(|v| !v.is_null()).cloned(),
            }),
            _ => Err("each action needs a name and an args object".into()),
        }
    }
}

/// One unit of a deploy: a name, its scene script (an IIFE that registers at runtime) and, for a
/// component, its manifest and optional install `options` (`components::parse_options`). The app
/// unit has neither, and may carry a `"use node"` module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    pub js: String,
    pub manifest: Option<crate::components::Manifest>,
    pub options: Option<Value>,
    pub node: Option<NodeUnit>,
}

/// The units of a deploy, as `POST /admin/deploy` and `POST /admin/codegen` receive them and as
/// `scene_bundles.units` stores them. A value of this type always holds exactly one `app` unit
/// and any number of components with distinct names, each with a valid manifest
/// (`Units::parse`).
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

    fn manifest(message: impl Into<String>) -> Self {
        Self { code: "invalid_manifest", message: message.into() }
    }
}

/// The request shape, for error messages.
const UNITS_SHAPE: &str = r#"{"units": [{"name": "app", "js": "<bundle>"}]}"#;

impl Units {
    /// The single `app` unit with `js`.
    pub fn app(js: impl Into<String>) -> Self {
        Self(vec![Unit { name: APP_UNIT.to_string(), js: js.into(), manifest: None, options: None, node: None }])
    }

    pub fn list(&self) -> &[Unit] {
        &self.0
    }

    /// The app unit's `"use node"` module, if it has one.
    pub fn node(&self) -> Option<&NodeUnit> {
        self.0.iter().find(|unit| unit.name == APP_UNIT).and_then(|unit| unit.node.as_ref())
    }

    pub fn node_mut(&mut self) -> Option<&mut NodeUnit> {
        self.0.iter_mut().find(|unit| unit.name == APP_UNIT).and_then(|unit| unit.node.as_mut())
    }

    /// The module as the Node pool loads it.
    pub fn node_module(&self) -> Option<Arc<crate::node::pool::Artifact>> {
        self.node().map(|node| {
            Arc::new(crate::node::pool::Artifact { hash: node.hash.clone(), source: node.source.clone() })
        })
    }

    /// The `app` unit's script.
    pub fn app_js(&self) -> &str {
        // `parse` and `app` guarantee there is exactly one `app` unit.
        self.0.iter().find(|unit| unit.name == APP_UNIT).map_or("", |unit| unit.js.as_str())
    }

    /// The manifests of the component units, in list order.
    pub fn components(&self) -> Vec<&crate::components::Manifest> {
        self.0.iter().filter_map(|unit| unit.manifest.as_ref()).collect()
    }

    /// The component units as installed (manifest and options), in list order.
    pub fn installed(&self) -> Vec<crate::components::Installed> {
        self.0
            .iter()
            .filter_map(|unit| {
                let manifest = unit.manifest.clone()?;
                Some(crate::components::Installed { manifest, options: unit.options.clone() })
            })
            .collect()
    }

    /// Bytes of JS across every unit (the `MAX_BUNDLE_BYTES` limit applies to the sum).
    pub fn js_len(&self) -> usize {
        self.0.iter().map(|unit| unit.js.len()).sum()
    }

    /// The scene JS the engine runs. The app unit alone is its script, unchanged. With
    /// components, each unit is its own block, components first in list order and the app last,
    /// each preceded by the prelude's unit marker (`__vitralUnit`, see `script.rs`) so the
    /// registry records the unit of every declaration. Inside a block the marker is shadowed, so
    /// a unit's own code cannot reattribute declarations through the marker; this is not
    /// isolation (the JS is spliced in as text). A `const`, `let` or `class` stays inside its
    /// unit's block; a function declaration is still visible from later blocks, as in one script.
    pub fn scene_js(&self) -> String {
        if self.0.len() == 1 {
            return self.app_js().to_string();
        }
        let ordered = self
            .0
            .iter()
            .filter(|unit| unit.name != APP_UNIT)
            .chain(self.0.iter().filter(|unit| unit.name == APP_UNIT));
        let mut out = String::new();
        for unit in ordered {
            let name = serde_json::to_string(&unit.name).unwrap_or_default();
            out.push_str(&format!("__vitralUnit({name});\n{{ let __vitralUnit; {{\n"));
            out.push_str(&unit.js);
            out.push_str("\n} }\n");
        }
        out
    }

    /// Validates a units list (the `units` of a request body or of a stored row): a non-empty
    /// JSON array of objects with string `name` and `js`; exactly one unit named `app`, without a
    /// `manifest` or `options`; every other unit a component with a valid name, a `manifest`
    /// object that passes `Manifest::parse` (code `invalid_manifest` otherwise) and, optionally,
    /// `options` that pass `components::parse_options` (code `bad_request` otherwise); no name
    /// twice. Other properties of a unit are ignored and not kept.
    pub fn parse(value: &Value) -> Result<Self, UnitsError> {
        Self::parse_as(value, false)
    }

    /// `parse` for a stored row (`scene_bundles.units`): the app unit's `node` is
    /// `{"hash", "actions"}`, without the module (`latest` reads it back).
    fn parse_stored(value: &Value) -> Result<Self, UnitsError> {
        Self::parse_as(value, true)
    }

    fn parse_as(value: &Value, stored: bool) -> Result<Self, UnitsError> {
        let Value::Array(items) = value else {
            return Err(UnitsError::bad(format!("\"units\" must be an array: expected {UNITS_SHAPE}")));
        };
        if items.is_empty() {
            return Err(UnitsError::bad(format!(
                "\"units\" is empty: send exactly one unit named \"{APP_UNIT}\", {UNITS_SHAPE}"
            )));
        }
        let mut units: Vec<Unit> = Vec::with_capacity(items.len());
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
            // Postgres cannot store it: refused here, before a deploy reconciles anything.
            if js.contains('\0') {
                return Err(UnitsError::bad(format!("units[{at}].js contains the NUL character (\\u0000)")));
            }
            if units.iter().any(|seen| seen.name == *name) {
                return Err(UnitsError::bad(if name == APP_UNIT {
                    format!("units[{at}]: a second unit named \"{APP_UNIT}\"; send exactly one")
                } else {
                    format!("units[{at}]: unit {name:?} appears twice")
                }));
            }
            let node = match map.get("node") {
                None | Some(Value::Null) => None,
                Some(_) if name != APP_UNIT => {
                    return Err(UnitsError::bad(format!(
                        "units[{at}]: only the \"{APP_UNIT}\" unit can carry a \"node\" module"
                    )));
                }
                Some(raw) => Some(parse_node(at, raw, stored)?),
            };
            let (manifest, options) = if name == APP_UNIT {
                if map.contains_key("manifest") {
                    return Err(UnitsError::bad(format!(
                        "units[{at}]: the \"{APP_UNIT}\" unit has no manifest (only components carry one)"
                    )));
                }
                if map.contains_key("options") {
                    return Err(UnitsError::bad(format!(
                        "units[{at}]: the \"{APP_UNIT}\" unit has no options (only components carry them)"
                    )));
                }
                (None, None)
            } else {
                crate::components::validate_name(name)
                    .map_err(|err| UnitsError::bad(format!("units[{at}]: {err}")))?;
                let Some(raw) = map.get("manifest") else {
                    return Err(UnitsError::manifest(format!(
                        "units[{at}]: component unit {name:?} needs its \"manifest\" (vitral.component.json)"
                    )));
                };
                let manifest = crate::components::Manifest::parse(name, raw)
                    .map_err(|err| UnitsError::manifest(format!("unit {name:?}: manifest: {err}")))?;
                let options = match map.get("options") {
                    None => None,
                    Some(raw) => Some(
                        crate::components::parse_options(raw)
                            .map_err(|err| UnitsError::bad(format!("units[{at}] ({name:?}): {err}")))?,
                    ),
                };
                (Some(manifest), options)
            };
            units.push(Unit { name: name.clone(), js: js.clone(), manifest, options, node });
        }
        if !units.iter().any(|unit| unit.name == APP_UNIT) {
            return Err(UnitsError::bad(format!(
                "no unit named \"{APP_UNIT}\": send exactly one, next to the components, {UNITS_SHAPE}"
            )));
        }
        Ok(Self(units))
    }

    /// The JSON stored in `scene_bundles.units`: `[{"name": …, "js": …, "manifest"?: …,
    /// "options"?: …}, …]`. The manifest and the options are stored as they were sent.
    pub fn to_json(&self) -> Value {
        Value::Array(
            self.0
                .iter()
                .map(|unit| {
                    let mut out = json!({ "name": unit.name, "js": unit.js });
                    if let Some(manifest) = &unit.manifest {
                        out["manifest"] = manifest.raw.clone();
                    }
                    if let Some(options) = &unit.options {
                        out["options"] = options.clone();
                    }
                    if let Some(node) = &unit.node {
                        out["node"] = json!({
                            "hash": node.hash,
                            "actions": node.actions.iter().map(NodeAction::to_json).collect::<Vec<_>>(),
                        });
                    }
                    out
                })
                .collect(),
        )
    }

    /// The canonical encoding the bundle hash is taken over. Compact JSON (no whitespace) of the
    /// array of units in list order; each unit is an object with its keys in lexicographic order:
    /// `js` and `name` for the app (plus `node`, the module's SHA-256, when it has one), `js`,
    /// `manifest`, `name` and (only when the unit has them) `options` for a component; the manifest and the options have their object keys sorted at
    /// every level (`components::canonical_json`); strings are
    /// escaped as `serde_json` writes them, which for any valid UTF-8 text is what
    /// `JSON.stringify` writes too (and so are integers). For the app unit alone:
    /// `[{"js":"<bundle>","name":"app"}]`. Built by hand so it does not depend on how a
    /// `serde_json::Map` orders keys.
    pub fn canonical(&self) -> String {
        let text = |value: &str| serde_json::to_string(value).unwrap_or_default();
        let items: Vec<String> = self
            .0
            .iter()
            .map(|unit| {
                let manifest = unit.manifest.as_ref().map_or(String::new(), |manifest| {
                    format!("\"manifest\":{},", crate::components::canonical_json(&manifest.raw))
                });
                let node = unit
                    .node
                    .as_ref()
                    .map_or(String::new(), |node| format!(",\"node\":{}", text(&node.hash)));
                let options = unit.options.as_ref().map_or(String::new(), |options| {
                    format!(",\"options\":{}", crate::components::canonical_json(options))
                });
                format!("{{\"js\":{},{manifest}\"name\":{}{node}{options}}}", text(&unit.js), text(&unit.name))
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    /// SHA-256 (lowercase hex) of `canonical()`: the bundle hash. It covers every unit, so a
    /// second unit changes it even when the app JS does not.
    pub fn sha256(&self) -> String {
        sha256_hex(&self.canonical())
    }
}

/// The `node` of a unit: `{"js"}` in a request, `{"hash", "actions"}` in a stored row.
fn parse_node(at: usize, raw: &Value, stored: bool) -> Result<NodeUnit, UnitsError> {
    let bad = |what: &str| UnitsError::bad(format!("units[{at}].node {what}"));
    let Value::Object(map) = raw else {
        return Err(bad("must be an object: {\"js\": \"<ES module>\"}"));
    };
    if !stored {
        let Some(Value::String(js)) = map.get("js").filter(|js| js.as_str().is_some_and(|s| !s.is_empty())) else {
            return Err(bad("needs a non-empty string \"js\": the bundled ES module"));
        };
        if js.contains('\0') {
            return Err(bad("contains the NUL character (\\u0000)"));
        }
        if js.len() > MAX_NODE_BYTES {
            return Err(bad(&format!("is too large: {} bytes (limit {MAX_NODE_BYTES})", js.len())));
        }
        return Ok(NodeUnit { hash: sha256_hex(js), source: js.clone(), actions: Vec::new() });
    }
    let hash = map.get("hash").and_then(Value::as_str).filter(|h| !h.is_empty());
    let actions = map.get("actions").and_then(Value::as_array);
    let (Some(hash), Some(actions)) = (hash, actions) else {
        return Err(bad("is stored without its hash and actions"));
    };
    let actions = actions
        .iter()
        .map(NodeAction::parse)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| bad(&err))?;
    Ok(NodeUnit { hash: hash.to_string(), source: String::new(), actions })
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
    /// example a manifest a newer engine accepted and this one does not).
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
    let Some((id, sha256, js, units, applied_at)) = row else {
        return Ok(None);
    };
    let units = match units {
        None => Ok(Units::app(js)),
        Some(stored) => match Units::parse_stored(&stored) {
            Ok(units) => hydrate_node(pool, units).await,
            Err(err) => Err(format!("stored units: {}", err.message)),
        },
    };
    Ok(Some(Bundle { id, sha256, units, applied_at }))
}

/// Reads the app unit's module back from `node_artifacts`.
async fn hydrate_node(pool: &PgPool, mut units: Units) -> Result<Units, String> {
    let Some(node) = units.node_mut() else {
        return Ok(units);
    };
    let source: Option<String> = sqlx::query_scalar("SELECT source FROM node_artifacts WHERE sha256 = $1")
        .bind(&node.hash)
        .fetch_optional(pool)
        .await
        .map_err(|err| format!("node_artifacts: {err}"))?;
    let source = source.ok_or_else(|| format!("the stored node module {} is missing", node.hash))?;
    // The row is keyed by this hash: code that does not hash to it must not run under its name.
    if sha256_hex(&source) != node.hash {
        return Err(format!("the stored node module {} does not match its hash", node.hash));
    }
    node.source = source;
    Ok(units)
}

/// Stores a bundle that passed validation and reconciliation, and prunes old history. `Engine::deploy`
/// calls it right before the swap, which cannot fail: a crash between the two boots from this
/// bundle through the normal boot path. `units` holds the list; `js` keeps the app unit's script.
/// The `components` table follows the bundle in the same transaction.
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
    if let Some(node) = units.node() {
        sqlx::query("INSERT INTO node_artifacts (sha256, source) VALUES ($1, $2) ON CONFLICT (sha256) DO NOTHING")
            .bind(&node.hash)
            .bind(&node.source)
            .execute(&mut *tx)
            .await
            .map_err(e)?;
    }
    sqlx::query(
        "DELETE FROM scene_bundles WHERE id NOT IN \
         (SELECT id FROM scene_bundles ORDER BY id DESC LIMIT $1)",
    )
    .bind(BUNDLE_HISTORY)
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    // A module no remaining bundle refers to goes with the bundles that did.
    sqlx::query(
        "DELETE FROM node_artifacts a WHERE NOT EXISTS ( \
           SELECT 1 FROM scene_bundles b, jsonb_array_elements(coalesce(b.units, '[]'::jsonb)) u \
           WHERE u->'node'->>'hash' = a.sha256)",
    )
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    crate::components::sync_rows(&mut tx, &units.components())
        .await
        .map_err(|err| format!("components: {err}"))?;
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
    /// The app unit carries a `"use node"` module and this engine runs without Node
    /// (`VITRAL_NODE`). Nothing changed. The text names what to set.
    NodeUnavailable(String),
    /// The Node pool had no free worker in time to analyze the module. Nothing changed; try again.
    NodeBusy(String),
    /// The JS of all units together exceeds `MAX_BUNDLE_BYTES`.
    TooLarge(usize),
    /// Evaluation, registration, `access` or cron validation failed. Nothing changed.
    Invalid(String),
    /// A component load-time rule failed (`components.rs`: namespaces, a name two units declare,
    /// `conflicts`, a required variable, an engine capability). Nothing changed.
    Component(String),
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
                format!("bundle too large: {len} bytes of JS across all units (limit {MAX_BUNDLE_BYTES})")
            }
            Self::Invalid(err) | Self::Component(err) => err.clone(),
            Self::NodeUnavailable(err) | Self::NodeBusy(err) => err.clone(),
            Self::Reconcile(err) => format!("reconcile failed: {err}"),
            Self::Store(err) => format!("could not store the bundle: {err}"),
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::PushRequired => "push_mode_required",
            Self::InProgress => "deploy_in_progress",
            Self::NodeUnavailable(_) => crate::node::runtime::UNAVAILABLE_CODE,
            Self::NodeBusy(_) => "node_runtime_busy",
            Self::TooLarge(_) => "bundle_too_large",
            Self::Invalid(_) => "invalid_bundle",
            Self::Component(_) => "component_load_error",
            Self::Reconcile(_) => "reconcile_failed",
            Self::Store(_) => "store_failed",
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::PushRequired | Self::InProgress | Self::NodeUnavailable(_) => StatusCode::CONFLICT,
            Self::NodeBusy(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Invalid(_) | Self::Component(_) | Self::Reconcile(_) => StatusCode::BAD_REQUEST,
            Self::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// A failed attempt worth showing in `GET /admin/functions`. A refused one (wrong mode,
    /// another deploy running) is not.
    fn is_attempt(&self) -> bool {
        !matches!(
            self,
            Self::PushRequired | Self::InProgress | Self::NodeUnavailable(_) | Self::NodeBusy(_)
        )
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
    /// The components now live (manifest and options).
    pub components: Arc<Vec<crate::components::Installed>>,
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
    /// The live bundle's components (manifest and options), in list order (`GET /admin/components`).
    components: Arc<Vec<crate::components::Installed>>,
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
    /// `live` are the units the engine runs (their hash and components are reported).
    pub(crate) fn new(
        source: ScenesSource,
        live: &Units,
        applied_at: Option<DateTime<Utc>>,
        boot_error: Option<String>,
    ) -> Self {
        let last_error = boot_error.map(|message| LastError {
            message,
            sha256: String::new(),
            at: Utc::now(),
        });
        let status = Status {
            sha256: live.sha256(),
            applied_at,
            last_error,
            components: Arc::new(live.installed()),
        };
        Self {
            source,
            busy: AtomicBool::new(false),
            status: std::sync::Mutex::new(status),
        }
    }

    /// The live components (manifest and options), in list order.
    pub fn components(&self) -> Arc<Vec<crate::components::Installed>> {
        self.snapshot().components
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

    pub(crate) fn note_applied(&self, applied: &Applied) {
        let mut status = self.status.lock().unwrap_or_else(|err| err.into_inner());
        status.sha256 = applied.sha256.clone();
        status.applied_at = Some(applied.applied_at);
        status.last_error = None;
        status.components = applied.components.clone();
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

/// The live registry as a list: name, owning unit (`app` or a component's name), kind, visibility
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
                "unit": registry.func_unit(name),
                "kind": func.kind.as_str(),
                "runtime": func.tier.as_str(),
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
    crate::admin::allowed(engine, headers)?;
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

/// `POST /admin/deploy` with `{"units": [{"name": "app", "js": "<scene bundle>"}, …components]}`.
/// Admin token only, never from a browser. Push mode only (development). See the module docs and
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
    if let Err(res) = crate::admin::allowed(&engine, &headers) {
        return *res;
    }
    ok_json(merged(engine.deploy_status(), registry_json(&engine.registry_snapshot())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_module_travels_as_js_and_is_stored_as_hash_and_actions() {
        let request = json!([{ "name": "app", "js": "//", "node": { "js": "export const a = 1;" } }]);
        let mut units = Units::parse(&request).unwrap();
        let node = units.node().unwrap();
        assert_eq!(node.hash, sha256_hex("export const a = 1;"));
        assert_eq!(node.source, "export const a = 1;");
        assert!(node.actions.is_empty(), "what the client says about exports is not read");
        // The bundle hash covers the module, not what the worker says about it.
        let before = units.sha256();
        assert_ne!(before, Units::app("//").sha256());
        units.node_mut().unwrap().actions.push(NodeAction {
            name: "a".into(),
            args: json!({}),
            returns: None,
            access: Some(json!("user")),
        });
        assert_eq!(units.sha256(), before);
        // The stored form has no module: `latest` reads it back by hash.
        let stored = units.to_json();
        assert!(stored[0]["node"].get("js").is_none(), "{stored}");
        let back = Units::parse_stored(&stored).unwrap();
        let node = back.node().unwrap();
        assert_eq!((node.hash.as_str(), node.source.as_str()), (units.node().unwrap().hash.as_str(), ""));
        assert_eq!(node.actions, units.node().unwrap().actions);
        assert_eq!(back.sha256().len(), 64);
    }

    #[test]
    fn a_node_module_is_checked_when_the_units_are_read() {
        let bad = |node: Value| Units::parse(&json!([{ "name": "app", "js": "", "node": node }])).unwrap_err().message;
        assert!(bad(json!("x")).contains("object"));
        assert!(bad(json!({})).contains("\"js\""));
        assert!(bad(json!({ "js": "" })).contains("non-empty"));
        assert!(bad(json!({ "js": "a\u{0}b" })).contains("NUL"));
        assert!(bad(json!({ "js": "x".repeat(MAX_NODE_BYTES + 1) })).contains("too large"));
        // A request does not get to say what the module exports, and a stored row needs it.
        assert!(Units::parse_stored(&json!([{ "name": "app", "js": "", "node": { "js": "x" } }])).is_err());
        // Only the app unit has one.
        let component = json!([
            { "name": "app", "js": "" },
            { "name": "orgs", "js": "", "node": { "js": "x" }, "manifest": {} },
        ]);
        assert!(Units::parse(&component).unwrap_err().message.contains("only the \"app\" unit"));
    }

    #[test]
    fn the_node_refusals_have_their_own_codes_and_are_not_failed_attempts() {
        let err = DeployError::NodeUnavailable("node_runtime_unavailable: off".into());
        assert_eq!(err.code(), "node_runtime_unavailable");
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert!(!err.is_attempt());
        let busy = DeployError::NodeBusy("server busy".into());
        assert_eq!(busy.code(), "node_runtime_busy");
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!busy.is_attempt());
    }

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
            json!([{ "name": "app", "js": "x(\"\u{0}\");" }]),
        ] {
            let err = Units::parse(&units).unwrap_err();
            assert_eq!(err.code, "bad_request", "{units}: {}", err.message);
        }
    }

    fn manifest(name: &str) -> Value {
        json!({ "name": name, "package": format!("@vitral-dev/{name}"), "version": "1.0.0", "mode": "library" })
    }

    #[test]
    fn components_need_a_manifest_and_one_app_unit() {
        let units = json!([
            { "name": "orgs", "js": "o();", "manifest": manifest("orgs") },
            { "name": "app", "js": "a();" },
            { "name": "cf", "js": "c();", "manifest": manifest("cf"), "extra": 1 }
        ]);
        let parsed = Units::parse(&units).unwrap();
        assert_eq!(parsed.app_js(), "a();");
        assert_eq!(parsed.js_len(), 12);
        let names: Vec<&str> = parsed.components().iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["orgs", "cf"]);
        // Stored as sent, minus unknown unit properties; the manifest as it came.
        assert_eq!(
            parsed.to_json(),
            json!([
                { "name": "orgs", "js": "o();", "manifest": manifest("orgs") },
                { "name": "app", "js": "a();" },
                { "name": "cf", "js": "c();", "manifest": manifest("cf") }
            ])
        );
        assert_eq!(Units::parse(&parsed.to_json()).unwrap(), parsed);

        let cases = [
            // A component without the app unit.
            (json!([{ "name": "orgs", "js": "", "manifest": manifest("orgs") }]), "bad_request", "no unit named"),
            // Two app units.
            (json!([{ "name": "app", "js": "" }, { "name": "app", "js": "" }]), "bad_request", "second unit"),
            // The same component twice.
            (
                json!([{ "name": "app", "js": "" }, { "name": "cf", "js": "", "manifest": manifest("cf") },
                       { "name": "cf", "js": "", "manifest": manifest("cf") }]),
                "bad_request",
                "twice",
            ),
            // A manifest on the app unit, even null.
            (json!([{ "name": "app", "js": "", "manifest": manifest("app") }]), "bad_request", "no manifest"),
            (json!([{ "name": "app", "js": "", "manifest": null }]), "bad_request", "no manifest"),
            // A component name that is not valid or is reserved.
            (json!([{ "name": "app", "js": "" }, { "name": "Cf", "js": "", "manifest": manifest("Cf") }]), "bad_request", "not valid"),
            (json!([{ "name": "app", "js": "" }, { "name": "auth", "js": "", "manifest": manifest("auth") }]), "bad_request", "reserved"),
            // A component without a manifest, or with a bad one.
            (json!([{ "name": "app", "js": "" }, { "name": "cf", "js": "" }]), "invalid_manifest", "needs its \"manifest\""),
            (
                json!([{ "name": "app", "js": "" }, { "name": "cf", "js": "", "manifest": manifest("orgs") }]),
                "invalid_manifest",
                "must equal the unit name",
            ),
            (
                json!([{ "name": "app", "js": "" }, { "name": "cf", "js": "", "manifest": { "name": "cf" } }]),
                "invalid_manifest",
                "unit \"cf\": manifest: package is required",
            ),
        ];
        for (units, code, needle) in cases {
            let err = Units::parse(&units).unwrap_err();
            assert_eq!(err.code, code, "{units}: {}", err.message);
            assert!(err.message.contains(needle), "{units}: {} (expected {needle:?})", err.message);
        }
    }

    #[test]
    fn a_component_unit_may_carry_options_and_the_app_unit_may_not() {
        let options = json!({ "hooks": { "sendInvitation": "mail:send" } });
        let units = json!([
            { "name": "orgs", "js": "o();", "manifest": manifest("orgs"), "options": options },
            { "name": "app", "js": "a();" }
        ]);
        let parsed = Units::parse(&units).unwrap();
        assert_eq!(parsed.list()[0].options, Some(options.clone()));
        assert_eq!(parsed.to_json(), units);
        assert_eq!(Units::parse(&parsed.to_json()).unwrap(), parsed);
        let installed = parsed.installed();
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].manifest.name, "orgs");
        assert_eq!(installed[0].options, Some(options));

        let cases = [
            (json!([{ "name": "app", "js": "", "options": {} }]), "has no options"),
            (json!([{ "name": "app", "js": "", "options": null }]), "has no options"),
            (
                json!([{ "name": "app", "js": "" }, { "name": "cf", "js": "", "manifest": manifest("cf"), "options": null }]),
                "units[1] (\"cf\"): options must be a JSON object",
            ),
            (
                json!([{ "name": "app", "js": "" }, { "name": "cf", "js": "", "manifest": manifest("cf"), "options": { "x": 0.5 } }]),
                "options.x must be an integer",
            ),
        ];
        for (units, needle) in cases {
            let err = Units::parse(&units).unwrap_err();
            assert_eq!(err.code, "bad_request", "{units}: {}", err.message);
            assert!(err.message.contains(needle), "{units}: {} (expected {needle:?})", err.message);
        }
    }

    #[test]
    fn components_are_evaluated_first_each_in_its_own_marked_block() {
        // The app alone runs unchanged (dir mode and app-only bundles).
        assert_eq!(Units::app("a();").scene_js(), "a();");
        let units = Units::parse(&json!([
            { "name": "app", "js": "a();" },
            { "name": "orgs", "js": "o();", "manifest": manifest("orgs") }
        ]))
        .unwrap();
        let js = units.scene_js();
        let orgs = js.find("__vitralUnit(\"orgs\");").unwrap();
        let app = js.find("__vitralUnit(\"app\");").unwrap();
        assert!(orgs < js.find("o();").unwrap() && js.find("o();").unwrap() < app && app < js.find("a();").unwrap(), "{js}");
        assert_eq!(js.matches("{ let __vitralUnit; {").count(), 2, "{js}");
    }

    #[test]
    fn the_bundle_hash_covers_the_canonical_units_list() {
        let units = Units::app("q(\"a\");\n\u{1}ñ/");
        assert_eq!(units.canonical(), "[{\"js\":\"q(\\\"a\\\");\\n\\u0001ñ/\",\"name\":\"app\"}]");
        assert_eq!(units.sha256(), sha256_hex(&units.canonical()));
        assert_ne!(units.sha256(), sha256_hex(units.app_js()));
        // A component changes the hash even with the same app JS, and its manifest is part of it,
        // with keys sorted at every level.
        let two = Units::parse(&json!([
            { "name": "app", "js": units.app_js() },
            { "name": "cf", "js": "", "manifest": { "version": "1", "name": "cf", "package": "p", "mode": "isolated" } }
        ]))
        .unwrap();
        assert_ne!(two.sha256(), units.sha256());
        assert_eq!(
            two.canonical(),
            "[{\"js\":\"q(\\\"a\\\");\\n\\u0001ñ/\",\"name\":\"app\"},\
             {\"js\":\"\",\"manifest\":{\"mode\":\"isolated\",\"name\":\"cf\",\"package\":\"p\",\"version\":\"1\"},\"name\":\"cf\"}]"
        );
        let bumped = Units::parse(&json!([
            { "name": "app", "js": units.app_js() },
            { "name": "cf", "js": "", "manifest": { "version": "2", "name": "cf", "package": "p", "mode": "isolated" } }
        ]))
        .unwrap();
        assert_ne!(bumped.sha256(), two.sha256());
        // Options are hashed after `name`, keys sorted; a unit without them hashes as before.
        let with_options = Units::parse(&json!([
            { "name": "app", "js": units.app_js() },
            { "name": "cf", "js": "", "options": { "z": 1, "hooks": { "b": "x", "a": "y" } },
              "manifest": { "version": "1", "name": "cf", "package": "p", "mode": "isolated" } }
        ]))
        .unwrap();
        assert_eq!(
            with_options.canonical(),
            "[{\"js\":\"q(\\\"a\\\");\\n\\u0001ñ/\",\"name\":\"app\"},\
             {\"js\":\"\",\"manifest\":{\"mode\":\"isolated\",\"name\":\"cf\",\"package\":\"p\",\"version\":\"1\"},\"name\":\"cf\",\
             \"options\":{\"hooks\":{\"a\":\"y\",\"b\":\"x\"},\"z\":1}}]"
        );
        assert_ne!(with_options.sha256(), two.sha256());
    }

    #[test]
    fn a_component_load_error_is_a_400_with_its_own_code_and_counts_as_an_attempt() {
        let err = DeployError::Component("unit \"cf\": …".into());
        assert_eq!(err.code(), "component_load_error");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert!(err.is_attempt());
    }

    fn applied(sha256: &str) -> Applied {
        Applied {
            sha256: sha256.into(),
            applied_at: Utc::now(),
            registry: Registry::default(),
            warnings: Vec::new(),
            components: Arc::new(Vec::new()),
        }
    }

    #[test]
    fn a_refused_deploy_does_not_count_as_the_last_error() {
        let tracker = Tracker::new(ScenesSource::Push, &Units::app(""), None, None);
        tracker.note_failed("abc", &DeployError::InProgress);
        assert!(tracker.status_json()["lastError"].is_null());
        tracker.note_failed("abc", &DeployError::Invalid("boom".into()));
        assert_eq!(tracker.status_json()["lastError"]["message"], "boom");
        tracker.note_applied(&applied("def"));
        assert!(tracker.status_json()["lastError"].is_null());
        assert_eq!(tracker.status_json()["sha256"], "def");
    }

    #[test]
    fn one_deploy_at_a_time() {
        let tracker = Tracker::new(ScenesSource::Push, &Units::app(""), None, None);
        let first = tracker.begin().expect("first");
        assert!(tracker.in_progress());
        assert!(tracker.begin().is_none());
        drop(first);
        assert!(!tracker.in_progress());
        assert!(tracker.begin().is_some());
    }
}
