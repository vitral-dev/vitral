//! Components: packaging and load-time checks.
//!
//! A deploy (`POST /admin/deploy`, push mode) is a list of units: the project's own scenes (`app`)
//! and one unit per installed component. A component unit carries its manifest (the package's
//! `vitral.component.json`). The engine evaluates each unit in its own block (components first, in
//! list order, then the app), records which unit declared every function, table, index, route,
//! cron and migration (`registry::Owners`), and rejects the whole deploy, with nothing changed, if
//! a rule below is broken:
//!
//! - a component declares something outside its namespace: functions `<ns>:<name>` (or one of its
//!   `legacyNames`), tables `<ns>` or `<ns>_<name>` (or one its manifest lists as `"shared"`),
//!   indexes, search and vector indexes and migrations on those tables, routes under
//!   `/http/<ns>/`, crons and migrations named `<ns>.<name>`;
//! - two units declare the same name;
//! - a unit (the app or another component) declares something inside a component's namespace;
//! - a component lists another installed one in `conflicts`;
//! - a `required` variable of a manifest's `env` is not set;
//! - a manifest requires an engine capability (`engine.requires`) this engine does not announce;
//! - a declared hook that is not optional is not bound in the unit's `options.hooks`, or a binding
//!   names something that is not a function of the app with the hook's kind, or whose `args` do
//!   not accept what the manifest says the component sends; or `options.hooks` binds a hook the
//!   manifest does not declare.
//!
//! Nothing is enforced at run time: after a load, a function of any unit reads and writes any
//! table, `process.env` is one object for every unit, and the access gate is the same as before.
//! A hook binding is checked at load only; the component still calls the bound name itself.
//! `exports` and `load` are parsed and stored only. `SCENES_DIR` stays app-only.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::registry::{Kind, Registry, V};
use crate::subscribe::Engine;

/// What this engine announces to `engine.requires`. Only what is built: `protected-tables` and
/// the rest of the run-time rules are not built yet and are not announced.
pub const CAPABILITIES: &[&str] = &["components-v1"];

/// Names a component cannot take: the app unit, the auth area, and words the engine uses as
/// function name prefixes or route roots.
pub const RESERVED_NAMES: &[&str] = &["app", "auth", "vitral", "http", "migration", "admin", "system"];

/// Longest component name.
pub const MAX_NAME_LEN: usize = 32;

/// Checks a component name: a lowercase ASCII letter, then lowercase letters or digits, up to
/// `MAX_NAME_LEN`, and not a reserved name. No `_` or `-`: the name is the prefix of its tables
/// (`<ns>_…`), and an underscore would let one namespace contain another's.
pub fn validate_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase());
    if !first_ok
        || name.len() > MAX_NAME_LEN
        || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
    {
        return Err(format!(
            "component name {name:?} is not valid: a lowercase letter, then lowercase letters or digits, up to {MAX_NAME_LEN}"
        ));
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(format!("component name {name:?} is reserved"));
    }
    Ok(())
}

/// `mode` of a manifest. The engine applies the same load-time checks to both; a run-time
/// difference is not enforced yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Library,
    Isolated,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Isolated => "isolated",
        }
    }
}

/// One entry of a manifest's `env`: an exact name or a pattern with one `*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvKey {
    Name(String),
    Pattern(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvEntry {
    pub key: EnvKey,
    /// Only on an exact name: the deploy fails if the variable is not set.
    pub required: bool,
    pub secret: bool,
}

impl EnvEntry {
    /// Whether `name` is this entry's variable (the exact name, or a match of the pattern).
    pub fn matches(&self, name: &str) -> bool {
        match &self.key {
            EnvKey::Name(exact) => exact == name,
            EnvKey::Pattern(pattern) => {
                let (head, tail) = pattern.split_once('*').unwrap_or((pattern, ""));
                name.len() > head.len() + tail.len() && name.starts_with(head) && name.ends_with(tail)
            }
        }
    }
}

/// The role a manifest gives a table in `tables`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableRole {
    /// A table outside the `<ns>_` prefix that the component declares (`members`).
    Shared,
    /// A table of the component meant to be hidden from the Data Browser and SQL views (stored
    /// only; not enforced yet).
    Hidden,
}

impl TableRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Hidden => "hidden",
        }
    }
}

/// The kind of function a hook is bound to: one of the engine's internal function classes that
/// something can call today (the scheduler, `ctx.runMutation`). `internalQuery` is not one of
/// them: nothing can call an internal query yet, so a manifest that declares such a hook is
/// refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    InternalAction,
    InternalMutation,
}

impl HookKind {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "internalAction" => Some(Self::InternalAction),
            "internalMutation" => Some(Self::InternalMutation),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InternalAction => "internalAction",
            Self::InternalMutation => "internalMutation",
        }
    }

    fn kind(self) -> Kind {
        match self {
            Self::InternalAction => Kind::Action,
            Self::InternalMutation => Kind::Mutation,
        }
    }
}

/// The type of one argument a hook sends. `Any` is any JSON value except `null`: a field the
/// component may leave out or send as `null` is declared optional (`"string?"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgType {
    String,
    Number,
    Boolean,
    Any,
}

impl ArgType {
    fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Any => "any",
        }
    }
}

/// One field of what a hook sends: its type, and whether the component may leave it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookArg {
    pub ty: ArgType,
    pub optional: bool,
}

impl HookArg {
    /// `string`, `number`, `boolean` or `any`, with an optional `?` suffix.
    fn parse(text: &str) -> Option<Self> {
        let (base, optional) = match text.strip_suffix('?') {
            Some(base) => (base, true),
            None => (text, false),
        };
        let ty = match base {
            "string" => ArgType::String,
            "number" => ArgType::Number,
            "boolean" => ArgType::Boolean,
            "any" => ArgType::Any,
            _ => return None,
        };
        Some(Self { ty, optional })
    }

    fn label(self) -> String {
        format!("{}{}", self.ty.as_str(), if self.optional { "?" } else { "" })
    }
}

/// A hook a manifest declares: a function of the app the component calls by the name the
/// install binds (`options.hooks.<name>`), the class that function must be, and the arguments
/// the component sends it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    pub name: String,
    pub kind: HookKind,
    /// An optional hook may stay unbound; the component then does without it.
    pub optional: bool,
    pub args: BTreeMap<String, HookArg>,
}

/// Longest hook name.
pub const MAX_HOOK_NAME_LEN: usize = 64;

/// Largest `options` of a component unit, in bytes of compact JSON.
pub const MAX_OPTIONS_BYTES: usize = 64 * 1024;

/// A component's manifest (`vitral.component.json`), validated. `raw` is the JSON as sent: it is
/// what `scene_bundles.units` stores and what the bundle hash covers. Unknown top-level keys are
/// kept in `raw` and otherwise ignored; `engine.requires` is how a manifest asks for something
/// this engine must understand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub name: String,
    pub package: String,
    pub version: String,
    pub schema_version: Option<u64>,
    pub mode: Mode,
    pub engine_requires: Vec<String>,
    pub env: Vec<EnvEntry>,
    /// Function names (a string or `{ "name", … }`), as given. Not enforced at run time.
    pub exports: Vec<Value>,
    pub load: Vec<String>,
    /// The hooks the component calls, checked at load against the unit's `options.hooks`.
    pub hooks: Vec<Hook>,
    pub conflicts: Vec<String>,
    pub tables: BTreeMap<String, TableRole>,
    pub legacy_names: Vec<String>,
    pub raw: Value,
}

/// Reads an optional array of strings: absent or `null` is empty; each item a non-empty string.
fn strings(map: &Map<String, Value>, key: &str, max_len: usize) -> Result<Vec<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(at, item)| match item {
                Value::String(text) if !text.is_empty() && text.len() <= max_len => Ok(text.clone()),
                _ => Err(format!("{key}[{at}] must be a non-empty string of at most {max_len} characters")),
            })
            .collect(),
        Some(_) => Err(format!("{key} must be an array of strings")),
    }
}

fn text_field(map: &Map<String, Value>, key: &str, max_len: usize) -> Result<String, String> {
    match map.get(key) {
        Some(Value::String(text))
            if !text.is_empty() && text.len() <= max_len && !text.chars().any(|c| c.is_whitespace() || c.is_control()) =>
        {
            Ok(text.clone())
        }
        Some(_) => Err(format!("{key} must be a non-empty string without spaces, at most {max_len} characters")),
        None => Err(format!("{key} is required")),
    }
}

fn flag(map: &Map<String, Value>, key: &str, at: usize) -> Result<bool, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("env[{at}].{key} must be a boolean")),
    }
}

/// Whether `table` has the component's own prefix: `<ns>` itself or `<ns>_<something>`.
fn prefixed_table(ns: &str, table: &str) -> bool {
    table == ns || table.strip_prefix(ns).and_then(|rest| rest.strip_prefix('_')).is_some_and(|rest| !rest.is_empty())
}

/// Walks the whole manifest (keys and values): no string or key may hold the NUL character, which
/// Postgres jsonb cannot store (the deploy would fail at `store`, after reconciling), and every
/// number must be an integer, which jsonb returns as written (it rewrites `1e2` or `1.50`, and the
/// bundle hash taken at the next boot would differ from the one the deploy reported).
/// `path` is where `value` sits (`""` for the manifest itself), e.g. `env[0].name`.
fn check_stored_form(value: &Value, path: &str) -> Result<(), String> {
    const NUL: &str = "contains the NUL character (\\u0000)";
    match value {
        Value::String(text) if text.contains('\0') => Err(format!("{path} {NUL}")),
        Value::Number(n) if !(n.is_i64() || n.is_u64()) => {
            Err(format!("{path} must be an integer (a manifest number has no fraction or exponent)"))
        }
        Value::Array(items) => {
            for (at, item) in items.iter().enumerate() {
                check_stored_form(item, &format!("{path}[{at}]"))?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (key, item) in map {
                let shown = key.escape_debug();
                let inner = if path.is_empty() { shown.to_string() } else { format!("{path}.{shown}") };
                if key.contains('\0') {
                    return Err(format!("key {inner} {NUL}"));
                }
                check_stored_form(item, &inner)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Whether `name` is `<ns><sep><something>`.
fn prefixed(ns: &str, sep: char, name: &str) -> bool {
    name.strip_prefix(ns).and_then(|rest| rest.strip_prefix(sep)).is_some_and(|rest| !rest.is_empty())
}

impl Manifest {
    /// Validates the manifest of the unit named `unit`. The message does not name the unit; the
    /// caller adds it.
    pub fn parse(unit: &str, raw: &Value) -> Result<Self, String> {
        let Value::Object(map) = raw else {
            return Err("the manifest must be a JSON object".into());
        };
        check_stored_form(raw, "")?;
        let name = match map.get("name") {
            Some(Value::String(name)) => name.clone(),
            _ => return Err("name is required and must be a string".into()),
        };
        if name != unit {
            return Err(format!("name {name:?} must equal the unit name {unit:?}"));
        }
        validate_name(&name)?;
        let package = text_field(map, "package", 214)?;
        let version = text_field(map, "version", 64)?;
        let schema_version = match map.get("schemaVersion") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|n| *n <= i32::MAX as u64)
                    .ok_or_else(|| "schemaVersion must be a non-negative integer".to_string())?,
            ),
        };
        let mode = match map.get("mode") {
            Some(Value::String(mode)) if mode == "library" => Mode::Library,
            Some(Value::String(mode)) if mode == "isolated" => Mode::Isolated,
            Some(_) => return Err("mode must be \"library\" or \"isolated\"".into()),
            None => return Err("mode is required (\"library\" or \"isolated\")".into()),
        };
        let engine_requires = match map.get("engine") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Object(engine)) => {
                strings(engine, "requires", 64).map_err(|err| format!("engine.{err}"))?
            }
            Some(_) => return Err("engine must be an object".into()),
        };
        let env = parse_env(map.get("env"))?;
        let legacy_names = strings(map, "legacyNames", 256)?;
        for legacy in &legacy_names {
            if legacy.starts_with("http:") || legacy.starts_with("migration:") {
                return Err(format!("legacyNames: {legacy:?} uses a prefix the engine reserves"));
            }
        }
        let exports = match map.get("exports") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return Err("exports must be an array".into()),
        };
        for (at, item) in exports.iter().enumerate() {
            let export = match item {
                Value::String(text) => text.as_str(),
                Value::Object(entry) => match entry.get("name") {
                    Some(Value::String(text)) => text.as_str(),
                    _ => return Err(format!("exports[{at}].name must be a string")),
                },
                _ => return Err(format!("exports[{at}] must be a function name or an object with \"name\"")),
            };
            if !prefixed(&name, ':', export) && !legacy_names.iter().any(|legacy| legacy == export) {
                return Err(format!(
                    "exports[{at}]: {export:?} is not a function of this component (\"{name}:<name>\" or one of legacyNames)"
                ));
            }
        }
        let load = strings(map, "load", 128)?;
        let hooks = parse_hooks(map.get("hooks"))?;
        let mut conflicts = strings(map, "conflicts", MAX_NAME_LEN)?;
        for other in &conflicts {
            validate_name(other).map_err(|err| format!("conflicts: {err}"))?;
            if *other == name {
                return Err("conflicts lists the component itself".into());
            }
        }
        conflicts.sort();
        conflicts.dedup();
        let mut tables = BTreeMap::new();
        match map.get("tables") {
            None | Some(Value::Null) => {}
            Some(Value::Object(entries)) => {
                for (table, role) in entries {
                    let role = match role.as_str() {
                        Some("shared") => TableRole::Shared,
                        Some("hidden") => TableRole::Hidden,
                        _ => return Err(format!("tables.{table} must be \"shared\" or \"hidden\"")),
                    };
                    if table.is_empty() {
                        return Err("tables has an empty table name".into());
                    }
                    if crate::auth_area::is_reserved_document_table(table) {
                        return Err(format!("tables.{table}: {}", crate::auth_area::reserved_message(table)));
                    }
                    let own = prefixed_table(&name, table);
                    if role == TableRole::Shared && own {
                        return Err(format!(
                            "tables.{table} is \"shared\" but already has the component's prefix; list only tables outside \"{name}_\""
                        ));
                    }
                    if role == TableRole::Hidden && !own {
                        return Err(format!(
                            "tables.{table} is \"hidden\" but is not a table of the component (\"{name}\" or \"{name}_<name>\")"
                        ));
                    }
                    tables.insert(table.clone(), role);
                }
            }
            Some(_) => return Err("tables must be an object of table name to \"shared\" or \"hidden\"".into()),
        }
        Ok(Self {
            name,
            package,
            version,
            schema_version,
            mode,
            engine_requires,
            env,
            exports,
            load,
            hooks,
            conflicts,
            tables,
            legacy_names,
            raw: raw.clone(),
        })
    }

    /// Whether the function `name` is in this component's namespace.
    pub fn owns_func(&self, name: &str) -> bool {
        prefixed(&self.name, ':', name) || self.legacy_names.iter().any(|legacy| legacy == name)
    }

    /// Whether `table` is in this component's namespace (its prefix or a `shared` table).
    pub fn owns_table(&self, table: &str) -> bool {
        prefixed_table(&self.name, table) || self.tables.get(table) == Some(&TableRole::Shared)
    }

    /// Whether an `httpAction` path (relative to `/http`) is under `/http/<ns>/`.
    pub fn owns_route(&self, path: &str) -> bool {
        path.strip_prefix('/')
            .and_then(|rest| rest.strip_prefix(self.name.as_str()))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// Whether a cron or migration name is `<ns>.<name>`.
    pub fn owns_scoped(&self, name: &str) -> bool {
        prefixed(&self.name, '.', name)
    }

    /// The fields of `GET /admin/components` that come from the manifest and the unit's
    /// `options`. `env` says whether each variable is set in `env` (for a pattern: whether any
    /// variable matches), never its value. Each hook carries the function `options.hooks` binds it
    /// to (`target`, `null` when unbound).
    pub fn to_json(&self, env: &crate::envvars::Snapshot, options: Option<&Value>) -> Value {
        let env: Vec<Value> = self
            .env
            .iter()
            .map(|entry| {
                let set = env.vars.keys().any(|name| entry.matches(name));
                let mut out = Map::new();
                match &entry.key {
                    EnvKey::Name(name) => out.insert("name".into(), json!(name)),
                    EnvKey::Pattern(pattern) => out.insert("pattern".into(), json!(pattern)),
                };
                out.insert("required".into(), json!(entry.required));
                out.insert("secret".into(), json!(entry.secret));
                out.insert("set".into(), json!(set));
                Value::Object(out)
            })
            .collect();
        let tables: Map<String, Value> =
            self.tables.iter().map(|(table, role)| (table.clone(), json!(role.as_str()))).collect();
        let hooks: Vec<Value> = self
            .hooks
            .iter()
            .map(|hook| {
                let args: Map<String, Value> =
                    hook.args.iter().map(|(field, arg)| (field.clone(), json!(arg.label()))).collect();
                json!({
                    "name": hook.name,
                    "kind": hook.kind.as_str(),
                    "optional": hook.optional,
                    "args": args,
                    "target": hook_binding(options, &hook.name).and_then(Value::as_str),
                })
            })
            .collect();
        json!({
            "name": self.name,
            "package": self.package,
            "version": self.version,
            "schemaVersion": self.schema_version,
            "mode": self.mode.as_str(),
            "engineRequires": self.engine_requires,
            "env": env,
            "exports": self.exports,
            "load": self.load,
            "hooks": hooks,
            "conflicts": self.conflicts,
            "tables": tables,
            "legacyNames": self.legacy_names,
            "options": options,
        })
    }
}

/// A component as installed: its manifest and the `options` its unit carried (`None` when the
/// unit had none). What the engine keeps of the live bundle's components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub manifest: Manifest,
    pub options: Option<Value>,
}

/// Validates a component unit's `options`: a JSON object, at most `MAX_OPTIONS_BYTES` of compact
/// JSON, with the same stored-form rules as a manifest (no NUL, integers only). What a known key
/// means is checked at load (`check_hooks` for `hooks`); other keys are stored and returned only.
pub fn parse_options(raw: &Value) -> Result<Value, String> {
    if !raw.is_object() {
        return Err("options must be a JSON object".into());
    }
    check_stored_form(raw, "options")?;
    let len = canonical_json(raw).len();
    if len > MAX_OPTIONS_BYTES {
        return Err(format!("options is {len} bytes of JSON (limit {MAX_OPTIONS_BYTES})"));
    }
    Ok(raw.clone())
}

/// `options.hooks.<name>` as sent, if `options.hooks` is an object that has it. `options.hooks:
/// null` binds nothing, like an absent `hooks`.
fn hook_binding<'a>(options: Option<&'a Value>, name: &str) -> Option<&'a Value> {
    options?.get("hooks")?.as_object()?.get(name)
}

/// Reads a manifest's `hooks`: absent or `null` is none; otherwise an array of
/// `{ "name", "kind", "optional"?, "args"? }`. The list-of-names form is refused with a message
/// that names the object form, and so is `kind: "internalQuery"`: nothing can call an internal
/// query yet, so such a hook could never run.
fn parse_hooks(value: Option<&Value>) -> Result<Vec<Hook>, String> {
    const SHAPE: &str = r#"{"name": "sendInvitation", "kind": "internalAction", "args": {"email": "string"}}"#;
    let items = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(format!("hooks must be an array of hook declarations, each like {SHAPE}")),
    };
    let mut out: Vec<Hook> = Vec::with_capacity(items.len());
    for (at, item) in items.iter().enumerate() {
        let entry = match item {
            Value::Object(entry) => entry,
            Value::String(_) => {
                return Err(format!(
                    "hooks[{at}] is a bare name: the list-of-names form is not accepted; declare each hook as an object like {SHAPE}"
                ));
            }
            _ => return Err(format!("hooks[{at}] must be an object like {SHAPE}")),
        };
        let name = match entry.get("name") {
            Some(Value::String(name)) if valid_hook_name(name) => name.clone(),
            _ => {
                return Err(format!(
                    "hooks[{at}].name must be a letter, then letters, digits or '_', up to {MAX_HOOK_NAME_LEN}"
                ));
            }
        };
        if out.iter().any(|seen| seen.name == name) {
            return Err(format!("hooks[{at}]: hook {name:?} is declared twice"));
        }
        let kind = match entry.get("kind") {
            Some(Value::String(kind)) if kind == "internalQuery" => {
                return Err(format!(
                    "hooks[{at}].kind \"internalQuery\" is not accepted: nothing can call an internal query yet; use \"internalAction\" or \"internalMutation\""
                ));
            }
            Some(Value::String(kind)) => HookKind::parse(kind),
            _ => None,
        }
        .ok_or_else(|| format!("hooks[{at}].kind must be \"internalAction\" or \"internalMutation\""))?;
        let optional = match entry.get("optional") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => return Err(format!("hooks[{at}].optional must be a boolean")),
        };
        let mut args = BTreeMap::new();
        match entry.get("args") {
            None | Some(Value::Null) => {}
            Some(Value::Object(fields)) => {
                for (field, ty) in fields {
                    if field.is_empty() {
                        return Err(format!("hooks[{at}].args has an empty field name"));
                    }
                    let arg = ty.as_str().and_then(HookArg::parse).ok_or_else(|| {
                        format!(
                            "hooks[{at}].args.{field} must be \"string\", \"number\", \"boolean\" or \"any\", optionally with a \"?\" suffix"
                        )
                    })?;
                    args.insert(field.clone(), arg);
                }
            }
            Some(_) => return Err(format!("hooks[{at}].args must be an object of field name to type")),
        }
        out.push(Hook { name, kind, optional, args });
    }
    Ok(out)
}

fn valid_hook_name(name: &str) -> bool {
    name.len() <= MAX_HOOK_NAME_LEN
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_env(value: Option<&Value>) -> Result<Vec<EnvEntry>, String> {
    let items = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err("env must be an array".into()),
    };
    let mut out: Vec<EnvEntry> = Vec::with_capacity(items.len());
    for (at, item) in items.iter().enumerate() {
        let Value::Object(entry) = item else {
            return Err(format!("env[{at}] must be an object with \"name\" or \"pattern\""));
        };
        let key = match (entry.get("name"), entry.get("pattern")) {
            (Some(Value::String(name)), None) => {
                crate::envvars::validate_name(name).map_err(|err| format!("env[{at}].name: {err}"))?;
                EnvKey::Name(name.clone())
            }
            (None, Some(Value::String(pattern))) => {
                let stars = pattern.matches('*').count();
                let (head, _) = pattern.split_once('*').unwrap_or((pattern, ""));
                let filled = pattern.replace('*', "X");
                if stars != 1 || head.is_empty() || crate::envvars::validate_name(&filled).is_err() {
                    return Err(format!(
                        "env[{at}].pattern {pattern:?} must be a variable name with exactly one '*' after its first character"
                    ));
                }
                EnvKey::Pattern(pattern.clone())
            }
            _ => return Err(format!("env[{at}] must have exactly one of \"name\" or \"pattern\", as a string")),
        };
        let required = flag(entry, "required", at)?;
        let secret = flag(entry, "secret", at)?;
        if required && matches!(key, EnvKey::Pattern(_)) {
            return Err(format!("env[{at}]: required applies to an exact name, not a pattern"));
        }
        if out.iter().any(|seen| seen.key == key) {
            return Err(format!("env[{at}] repeats an earlier entry"));
        }
        out.push(EnvEntry { key, required, secret });
    }
    Ok(out)
}

/// The JSON of a manifest with object keys sorted at every level, compact: what the bundle hash
/// covers (`deploy::Units::canonical`).
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let items: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!("{}:{}", serde_json::to_string(key).unwrap_or_default(), canonical_json(&map[key]))
                })
                .collect();
            format!("{{{}}}", items.join(","))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(canonical_json).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

/// Joins load-time findings into one message, capped so a broken bundle does not answer with
/// thousands of lines.
fn findings(mut out: Vec<String>) -> Result<(), String> {
    const SHOWN: usize = 20;
    if out.is_empty() {
        return Ok(());
    }
    let more = out.len().saturating_sub(SHOWN);
    out.truncate(SHOWN);
    let mut text = out.join("; ");
    if more > 0 {
        text.push_str(&format!("; and {more} more"));
    }
    Err(text)
}

/// The checks that need only the manifests and the deployment's environment, before any code is
/// evaluated: conflicts, engine capabilities, required variables, and names two manifests both
/// claim (`shared` tables, `legacyNames`).
pub fn check_manifests(components: &[&Manifest], env: &crate::envvars::Snapshot) -> Result<(), String> {
    let mut out = Vec::new();
    let installed: BTreeSet<&str> = components.iter().map(|m| m.name.as_str()).collect();
    for manifest in components {
        let unit = &manifest.name;
        for other in &manifest.conflicts {
            if installed.contains(other.as_str()) {
                out.push(format!(
                    "unit \"{unit}\": conflicts with component \"{other}\", which is installed too (listed in \"{unit}\"'s conflicts)"
                ));
            }
        }
        for wanted in &manifest.engine_requires {
            if !CAPABILITIES.contains(&wanted.as_str()) {
                out.push(format!(
                    "unit \"{unit}\": requires engine capability \"{wanted}\", which this engine does not announce (it announces: {})",
                    CAPABILITIES.join(", ")
                ));
            }
        }
        for entry in &manifest.env {
            if let EnvKey::Name(name) = &entry.key
                && entry.required
                && !env.vars.contains_key(name)
            {
                out.push(format!(
                    "unit \"{unit}\": required environment variable {name} is not set (vitral env set {name}, or VITRAL_ENV_{name} in the container)"
                ));
            }
        }
        for other in components {
            if other.name == manifest.name {
                continue;
            }
            // A pair that both list the same name is reported once, from the first name in order.
            let first = manifest.name < other.name;
            for (table, role) in &manifest.tables {
                if *role != TableRole::Shared {
                    continue;
                }
                if prefixed_table(&other.name, table) {
                    out.push(format!(
                        "unit \"{unit}\": shared table \"{table}\" is inside the namespace of component \"{}\"",
                        other.name
                    ));
                } else if first && other.tables.get(table) == Some(&TableRole::Shared) {
                    out.push(format!(
                        "unit \"{unit}\": shared table \"{table}\" is also listed as shared by component \"{}\"",
                        other.name
                    ));
                }
            }
            for legacy in &manifest.legacy_names {
                if prefixed(&other.name, ':', legacy) {
                    out.push(format!(
                        "unit \"{unit}\": legacy name \"{legacy}\" is inside the namespace of component \"{}\"",
                        other.name
                    ));
                } else if first && other.legacy_names.contains(legacy) {
                    out.push(format!(
                        "unit \"{unit}\": legacy name \"{legacy}\" is also listed by component \"{}\"",
                        other.name
                    ));
                }
            }
        }
    }
    findings(out)
}

/// What a declaration is, for the namespace rules.
enum Target<'a> {
    Func(&'a str),
    Table(&'a str),
    Route(&'a str),
    Scoped(&'a str),
}

impl Target<'_> {
    fn owned_by(&self, manifest: &Manifest) -> bool {
        match self {
            Self::Func(name) => manifest.owns_func(name),
            Self::Table(table) => manifest.owns_table(table),
            Self::Route(path) => manifest.owns_route(path),
            Self::Scoped(name) => manifest.owns_scoped(name),
        }
    }

    fn rule(&self, ns: &str) -> String {
        match self {
            Self::Func(_) => format!("component functions are named \"{ns}:<name>\" or listed in legacyNames"),
            Self::Table(_) => format!(
                "component tables are named \"{ns}\" or \"{ns}_<name>\", or listed as \"shared\" in the manifest's tables"
            ),
            Self::Route(_) => format!("component routes are under /http/{ns}/"),
            Self::Scoped(_) => format!("component crons and migrations are named \"{ns}.<name>\""),
        }
    }
}

/// The checks on the evaluated registry: names two units declared, and every declaration against
/// the namespaces. `components` are the installed components; every other unit is `app`.
pub fn check_registry(components: &[&Manifest], registry: &Registry) -> Result<(), String> {
    let owners = registry.owners();
    let mut out: Vec<String> = owners.clashes.clone();
    let by_name: BTreeMap<&str, &Manifest> = components.iter().map(|m| (m.name.as_str(), *m)).collect();
    let mut check = |unit: &str, what: String, target: Target<'_>| {
        if unit != crate::deploy::APP_UNIT && !by_name.contains_key(unit) {
            // Only the engine writes unit markers; this is a guard, not an expected path.
            out.push(format!("{what} was declared by unknown unit \"{unit}\""));
            return;
        }
        if let Some(own) = by_name.get(unit)
            && !target.owned_by(own)
        {
            out.push(format!("unit \"{unit}\": {what} is outside its namespace ({})", target.rule(unit)));
        }
        for (other, manifest) in &by_name {
            if *other != unit && target.owned_by(manifest) {
                out.push(format!(
                    "unit \"{unit}\": {what} is inside the namespace of component \"{other}\" (only that component may declare it)"
                ));
            }
        }
    };
    for (name, unit) in &owners.funcs {
        if name.starts_with("http:") {
            // A route's function; the route itself is checked below.
            continue;
        }
        if let Some(migration) = name.strip_prefix("migration:")
            && owners.migrations.get(migration) == Some(unit)
        {
            // The function a `migration(…)` registers; the migration is checked below.
            continue;
        }
        check(unit, format!("function \"{name}\""), Target::Func(name));
    }
    for (table, unit) in &owners.tables {
        check(unit, format!("table \"{table}\""), Target::Table(table));
    }
    for ((table, name), unit) in &owners.indexes {
        check(unit, format!("index \"{name}\" on table \"{table}\""), Target::Table(table));
    }
    for ((table, field), unit) in &owners.searches {
        check(unit, format!("searchIndex on {table}.{field}"), Target::Table(table));
    }
    for ((table, field), unit) in &owners.vectors {
        check(unit, format!("vectorIndex on {table}.{field}"), Target::Table(table));
    }
    for ((method, path), unit) in &owners.routes {
        check(unit, format!("route {method} /http{path}"), Target::Route(path));
    }
    for (name, unit) in &owners.crons {
        check(unit, format!("cron \"{name}\""), Target::Scoped(name));
    }
    for (name, unit) in &owners.migrations {
        check(unit, format!("migration \"{name}\""), Target::Scoped(name));
        if let Some((table, _)) = registry.migration(name) {
            check(unit, format!("migration \"{name}\" on table \"{table}\""), Target::Table(&table));
        }
    }
    findings(out)
}

/// The engine's name for a function's class, as a scene declares it (`internalAction`, `query`,
/// `httpAction`, …).
fn func_class(func: &crate::registry::Func) -> &'static str {
    if func.http {
        return "httpAction";
    }
    match (func.internal, func.kind) {
        (true, Kind::Action) => "internalAction",
        (true, Kind::Mutation) => "internalMutation",
        (true, Kind::Query) => "internalQuery",
        (false, Kind::Action) => "action",
        (false, Kind::Mutation) => "mutation",
        (false, Kind::Query) => "query",
    }
}

/// Whether `validator` accepts every non-null value of `ty`. Exact for `boolean` (both values are
/// tried). For the others it is structural: `v.any()` accepts everything, `v.optional(x)` what
/// `x` does, `v.string()` / `v.number()` their type, and a union what one of its members accepts
/// whole (a union that covers a type only between several members, such as an id and the literal
/// `""`, is reported as not accepting it). `v.id(…)` refuses `""` and `v.int64()` refuses
/// fractions, so neither accepts every `string` / `number`.
fn accepts(validator: &V, ty: ArgType) -> bool {
    if ty == ArgType::Boolean {
        return [true, false]
            .iter()
            .all(|value| crate::registry::validate_value(validator, &json!(value)).is_ok());
    }
    match validator {
        V::Any => true,
        V::Optional(inner) => accepts(inner, ty),
        V::Union(members) => members.iter().any(|member| accepts(member, ty)),
        V::String => ty == ArgType::String,
        V::Number => ty == ArgType::Number,
        _ => false,
    }
}

/// Why the args validator `target` (a function's `args`) would refuse a call with what `hook`
/// sends. The engine checks a call's arguments with `registry::validate_args`: an argument the
/// target does not declare is refused, and so is a required one that is absent or `null`.
fn args_findings(hook: &Hook, target: &BTreeMap<String, V>) -> Vec<String> {
    let mut out = Vec::new();
    for (field, arg) in &hook.args {
        let Some(validator) = target.get(field) else {
            out.push(format!("it has no argument \"{field}\", which the hook sends ({})", arg.label()));
            continue;
        };
        if arg.optional && !matches!(validator, V::Optional(_)) {
            out.push(format!(
                "\"{field}\" may be absent or null ({}) but it requires it (declare it with v.optional)",
                arg.label()
            ));
        }
        if !accepts(validator, arg.ty) {
            out.push(format!("its validator for \"{field}\" does not accept every {}", arg.ty.as_str()));
        }
    }
    for (field, validator) in target {
        if !hook.args.contains_key(field) && !matches!(validator, V::Optional(_)) {
            out.push(format!("it requires \"{field}\", which the hook does not send"));
        }
    }
    out
}

/// The hook rules, on the evaluated registry. For each installed component: every key of
/// `options.hooks` is a hook its manifest declares; every hook that is not optional is bound; and
/// every binding names a function the app unit declares (not a route, a migration, or anything in
/// a component's namespace, its own included), of the hook's kind, whose `args` accept what the
/// hook sends (`args_findings`). `options.hooks` absent or `null` binds nothing.
pub fn check_hooks(installed: &[Installed], registry: &Registry) -> Result<(), String> {
    let mut out = Vec::new();
    for component in installed {
        let manifest = &component.manifest;
        let unit = &manifest.name;
        let options = component.options.as_ref();
        match options.and_then(|options| options.get("hooks")) {
            None | Some(Value::Null) => {}
            Some(Value::Object(bound)) => {
                for name in bound.keys() {
                    if !manifest.hooks.iter().any(|hook| hook.name == *name) {
                        let declared: Vec<&str> = manifest.hooks.iter().map(|hook| hook.name.as_str()).collect();
                        let declared =
                            if declared.is_empty() { "none".to_string() } else { declared.join(", ") };
                        out.push(format!(
                            "unit \"{unit}\": options.hooks.{name} binds a hook its manifest does not declare (declared: {declared})"
                        ));
                    }
                }
            }
            Some(_) => {
                out.push(format!(
                    "unit \"{unit}\": options.hooks must be an object of hook name to app function name"
                ));
                continue;
            }
        }
        for hook in &manifest.hooks {
            let what = format!("unit \"{unit}\": hook \"{}\"", hook.name);
            let kind = hook.kind.as_str();
            let target = match hook_binding(options, &hook.name) {
                None | Some(Value::Null) if hook.optional => continue,
                None | Some(Value::Null) => {
                    out.push(format!(
                        "{what} is not bound: set options.hooks.{} to a function of the app, an {kind}",
                        hook.name
                    ));
                    continue;
                }
                Some(Value::String(target)) if !target.is_empty() => target.as_str(),
                Some(_) => {
                    out.push(format!("{what}: options.hooks.{} must be a function name (a string)", hook.name));
                    continue;
                }
            };
            let bound = format!("{what} is bound to \"{target}\"");
            if target.starts_with("http:") || target.starts_with("migration:") {
                out.push(format!(
                    "{bound}, a route or migration function (a hook is bound to an {kind} of the app)"
                ));
                continue;
            }
            if let Some(owner) = installed.iter().find(|other| other.manifest.owns_func(target)) {
                let whose = if owner.manifest.name == *unit {
                    "its own namespace".to_string()
                } else {
                    format!("the namespace of component \"{}\"", owner.manifest.name)
                };
                out.push(format!("{bound}, which is inside {whose} (a hook is bound to a function of the app)"));
                continue;
            }
            let Some(func) = registry.get(target) else {
                out.push(format!("{bound}, which the app does not declare (declare it as an {kind})"));
                continue;
            };
            let declared_by = registry.func_unit(target);
            if declared_by != crate::deploy::APP_UNIT {
                out.push(format!("{bound}, which unit \"{declared_by}\" declares (a hook is bound to a function of the app)"));
                continue;
            }
            if func.http || !func.internal || func.kind != hook.kind.kind() {
                out.push(format!("{bound}, which is declared as {}; the hook needs an {kind}", func_class(func)));
                continue;
            }
            let problems = args_findings(hook, &func.args);
            if !problems.is_empty() {
                out.push(format!(
                    "{bound}, whose args do not accept what the hook sends: {}",
                    problems.join(", ")
                ));
            }
        }
    }
    findings(out)
}

/// A `components` row: name, installed_at, updated_at.
type TimesRow = (String, DateTime<Utc>, DateTime<Utc>);

/// `GET /admin/components`: the components of the live bundle (from their manifests), whether each
/// declared variable is set (never its value), when each one was installed and last updated, and
/// the capabilities this engine announces. Same auth as `GET /admin/functions`.
pub async fn http_components(State(engine): State<Arc<Engine>>, headers: HeaderMap) -> Response {
    if let Err(res) = crate::admin::allowed(&engine, &headers) {
        return *res;
    }
    let live = engine.live_components();
    let env = engine.env_snapshot();
    // Install and update times come from the `components` table, written with the stored bundle.
    // A component of the live bundle that has no row (a database restored without it) shows `null`.
    let rows: Result<Vec<TimesRow>, sqlx::Error> =
        sqlx::query_as("SELECT name, installed_at, updated_at FROM components")
            .fetch_all(engine.pool())
            .await;
    let times: BTreeMap<String, (DateTime<Utc>, DateTime<Utc>)> = match rows {
        Ok(rows) => rows.into_iter().map(|(name, at, up)| (name, (at, up))).collect(),
        Err(err) => {
            eprintln!("vitral: GET /admin/components: {err}");
            let body = json!({ "error": "internal error", "code": "internal" });
            let mut res = (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
            no_store(&mut res);
            return res;
        }
    };
    let components: Vec<Value> = live
        .iter()
        .map(|component| {
            let manifest = &component.manifest;
            let mut out = manifest.to_json(&env, component.options.as_ref());
            let at = times.get(&manifest.name);
            if let Value::Object(map) = &mut out {
                map.insert("installedAt".into(), json!(at.map(|(i, _)| i.to_rfc3339())));
                map.insert("updatedAt".into(), json!(at.map(|(_, u)| u.to_rfc3339())));
            }
            out
        })
        .collect();
    let mut res = Json(json!({ "components": components, "capabilities": CAPABILITIES })).into_response();
    no_store(&mut res);
    res
}

fn no_store(res: &mut Response) {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
}

/// Keeps the `components` table in step with a stored bundle, in its transaction: one row per
/// component of `components`; a row whose component is gone is deleted. `installed_at` stays from
/// the first deploy that had the component; `updated_at` moves when its manifest changes.
pub(crate) async fn sync_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    components: &[&Manifest],
) -> Result<(), sqlx::Error> {
    let names: Vec<String> = components.iter().map(|m| m.name.clone()).collect();
    sqlx::query("DELETE FROM components WHERE NOT (name = ANY($1))")
        .bind(&names)
        .execute(&mut **tx)
        .await?;
    for manifest in components {
        sqlx::query(
            "INSERT INTO components (name, package, version, schema_version, mode, manifest) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (name) DO UPDATE SET \
               package = excluded.package, version = excluded.version, \
               schema_version = excluded.schema_version, mode = excluded.mode, \
               manifest = excluded.manifest, \
               updated_at = CASE WHEN components.manifest IS DISTINCT FROM excluded.manifest \
                            THEN now() ELSE components.updated_at END",
        )
        .bind(&manifest.name)
        .bind(&manifest.package)
        .bind(&manifest.version)
        .bind(manifest.schema_version.map(|n| n as i64))
        .bind(manifest.mode.as_str())
        .bind(&manifest.raw)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf() -> Value {
        json!({
            "name": "cf",
            "package": "@example/cf",
            "version": "0.2.0",
            "schemaVersion": 3,
            "mode": "isolated",
            "engine": { "requires": ["components-v1"] },
            "env": [
                { "name": "CF_ENCRYPTION_KEY", "required": true, "secret": true },
                { "name": "CF_PUBLIC_URL" },
                { "pattern": "CF_*_CLIENT_SECRET", "secret": true }
            ],
            "exports": ["cf:trigger", { "name": "cf:fetch", "tenant": "caller" }],
            "load": ["defineAutomation"],
            "hooks": [],
            "conflicts": [],
            "tables": { "cf_connections": "hidden" }
        })
    }

    fn with(mut base: Value, key: &str, value: Value) -> Value {
        base[key] = value;
        base
    }

    fn without(mut base: Value, key: &str) -> Value {
        base.as_object_mut().unwrap().remove(key);
        base
    }

    #[test]
    fn a_full_manifest_parses() {
        let m = Manifest::parse("cf", &cf()).unwrap();
        assert_eq!(m.name, "cf");
        assert_eq!(m.package, "@example/cf");
        assert_eq!(m.version, "0.2.0");
        assert_eq!(m.schema_version, Some(3));
        assert_eq!(m.mode, Mode::Isolated);
        assert_eq!(m.engine_requires, vec!["components-v1"]);
        assert_eq!(m.env.len(), 3);
        assert!(m.env[0].required && m.env[0].secret);
        assert_eq!(m.env[2].key, EnvKey::Pattern("CF_*_CLIENT_SECRET".into()));
        assert_eq!(m.exports.len(), 2);
        assert_eq!(m.load, vec!["defineAutomation"]);
        assert_eq!(m.tables.get("cf_connections"), Some(&TableRole::Hidden));
        assert_eq!(m.raw, cf());
    }

    #[test]
    fn a_minimal_manifest_parses_with_defaults() {
        let raw = json!({ "name": "orgs", "package": "@vitral-dev/orgs", "version": "1.0.0", "mode": "library" });
        let m = Manifest::parse("orgs", &raw).unwrap();
        assert_eq!(m.mode, Mode::Library);
        assert_eq!(m.schema_version, None);
        assert!(m.engine_requires.is_empty() && m.env.is_empty() && m.conflicts.is_empty());
        assert!(m.hooks.is_empty());
        // Unknown keys are kept in `raw` and otherwise ignored.
        let extra = with(raw, "description", json!("x"));
        assert!(Manifest::parse("orgs", &extra).is_ok());
        // Any integer is fine, negative or past i64.
        let ints = with(extra, "limits", json!({ "a": -3, "b": [0, u64::MAX] }));
        assert!(Manifest::parse("orgs", &ints).is_ok());
    }

    #[test]
    fn bad_manifests_are_rejected() {
        let cases = [
            (json!("cf"), "object"),
            (with(cf(), "name", json!("other")), "unit name"),
            (without(cf(), "name"), "name is required"),
            (without(cf(), "package"), "package is required"),
            (with(cf(), "package", json!("")), "package"),
            (without(cf(), "version"), "version is required"),
            (with(cf(), "version", json!(2)), "version"),
            (with(cf(), "schemaVersion", json!(-1)), "schemaVersion"),
            (with(cf(), "schemaVersion", json!("3")), "schemaVersion"),
            (with(cf(), "schemaVersion", json!(1.5)), "schemaVersion"),
            (without(cf(), "mode"), "mode is required"),
            (with(cf(), "mode", json!("sandbox")), "mode must be"),
            (with(cf(), "engine", json!(["components-v1"])), "engine must be an object"),
            (with(cf(), "engine", json!({ "requires": "components-v1" })), "engine.requires"),
            (with(cf(), "engine", json!({ "requires": [""] })), "engine.requires[0]"),
            (with(cf(), "env", json!({})), "env must be an array"),
            (with(cf(), "env", json!([{ "name": "1BAD" }])), "env[0].name"),
            (with(cf(), "env", json!([{ "name": "A", "pattern": "A_*" }])), "exactly one"),
            (with(cf(), "env", json!([{}])), "exactly one"),
            (with(cf(), "env", json!([{ "pattern": "CF_X" }])), "exactly one '*'"),
            (with(cf(), "env", json!([{ "pattern": "*_KEY" }])), "exactly one '*'"),
            (with(cf(), "env", json!([{ "pattern": "CF_*_*" }])), "exactly one '*'"),
            (with(cf(), "env", json!([{ "pattern": "CF_*", "required": true }])), "exact name"),
            (with(cf(), "env", json!([{ "name": "A", "required": "yes" }])), "boolean"),
            (with(cf(), "env", json!([{ "name": "A" }, { "name": "A" }])), "repeats"),
            (with(cf(), "exports", json!("cf:trigger")), "exports must be an array"),
            (with(cf(), "exports", json!([1])), "exports[0]"),
            (with(cf(), "exports", json!(["other:trigger"])), "not a function of this component"),
            (with(cf(), "exports", json!([{ "tenant": "caller" }])), "exports[0].name"),
            (with(cf(), "load", json!([1])), "load[0]"),
            (with(cf(), "hooks", json!("x")), "hooks"),
            (with(cf(), "conflicts", json!(["Orgs"])), "conflicts"),
            (with(cf(), "conflicts", json!(["cf"])), "itself"),
            (with(cf(), "tables", json!([])), "tables must be an object"),
            (with(cf(), "tables", json!({ "cf_x": "private" })), "\"shared\" or \"hidden\""),
            (with(cf(), "tables", json!({ "cf_x": "shared" })), "already has the component's prefix"),
            (with(cf(), "tables", json!({ "members": "hidden" })), "not a table of the component"),
            (with(cf(), "tables", json!({ "auth_sessions": "shared" })), "auth"),
            (with(cf(), "legacyNames", json!(["http:GET /x"])), "reserves"),
            (with(cf(), "legacyNames", json!([""])), "legacyNames[0]"),
            // jsonb cannot store NUL, anywhere: keys and values, at any depth, known or not.
            (with(cf(), "version", json!("1\u{0}")), "version contains the NUL character"),
            (with(cf(), "hooks", json!({ "onX": "cf:a\u{0}" })), "hooks.onX contains the NUL"),
            (with(cf(), "tables", json!({ "x\u{0}": "shared" })), "key tables.x\\0 contains the NUL"),
            (with(cf(), "load", json!([{ "a": ["\u{0}"] }])), "load[0].a[0] contains the NUL"),
            (with(cf(), "extra\u{0}", json!(1)), "contains the NUL"),
            // jsonb rewrites non-integer numbers, so the hash at the next boot would differ.
            (with(cf(), "extra", json!({ "n": 1.5 })), "extra.n must be an integer"),
            (with(cf(), "extra", serde_json::from_str::<Value>("[1e2]").unwrap()), "extra[0] must be an integer"),
        ];
        for (raw, needle) in cases {
            let err = Manifest::parse("cf", &raw).unwrap_err();
            assert!(err.contains(needle), "{raw}: {err} (expected {needle:?})");
        }
    }

    #[test]
    fn component_names_are_lowercase_identifiers_and_not_reserved() {
        for good in ["cf", "orgs", "members", "a1"] {
            validate_name(good).unwrap();
        }
        for bad in ["", "Cf", "1cf", "c_f", "c-f", "_auth", "app", "auth", "vitral", &"a".repeat(33)] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn namespaces_cover_prefixes_shared_tables_and_legacy_names() {
        let raw = json!({
            "name": "orgs", "package": "@vitral-dev/orgs", "version": "1.0.0", "mode": "library",
            "tables": { "members": "shared" }, "legacyNames": ["memberAdd"]
        });
        let m = Manifest::parse("orgs", &raw).unwrap();
        assert!(m.owns_func("orgs:create") && m.owns_func("memberAdd"));
        assert!(!m.owns_func("orgs:") && !m.owns_func("orgsCreate") && !m.owns_func("orgsx:create"));
        assert!(m.owns_table("orgs") && m.owns_table("orgs_audit") && m.owns_table("members"));
        assert!(!m.owns_table("orgs_") && !m.owns_table("orgsx") && !m.owns_table("teams"));
        assert!(m.owns_route("/orgs/") && m.owns_route("/orgs/hook") && m.owns_route("/orgs"));
        assert!(!m.owns_route("/orgsx/") && !m.owns_route("/other/orgs/"));
        assert!(m.owns_scoped("orgs.sweep") && !m.owns_scoped("orgs:sweep") && !m.owns_scoped("orgs."));
    }

    #[test]
    fn env_patterns_match_one_or_more_characters_at_the_star() {
        let entry = EnvEntry { key: EnvKey::Pattern("CF_*_CLIENT_SECRET".into()), required: false, secret: true };
        assert!(entry.matches("CF_HUBSPOT_CLIENT_SECRET"));
        assert!(!entry.matches("CF__CLIENT_SECRET"));
        assert!(!entry.matches("CF_HUBSPOT_CLIENT_ID"));
    }

    #[test]
    fn manifest_checks_cover_conflicts_capabilities_env_and_shared_names() {
        let env = crate::envvars::compose(
            [("CF_PUBLIC_URL".to_string(), "x".to_string())].into_iter().collect(),
            BTreeMap::new(),
            0,
        );
        let base = |name: &str| json!({ "name": name, "package": "p", "version": "1", "mode": "library" });
        let parse = |raw: Value| Manifest::parse(raw["name"].as_str().unwrap(), &raw).unwrap();

        let a = parse(with(base("a"), "conflicts", json!(["b"])));
        let b = parse(base("b"));
        let err = check_manifests(&[&a, &b], &env).unwrap_err();
        assert!(err.contains("unit \"a\"") && err.contains("conflicts with component \"b\""), "{err}");
        check_manifests(&[&a], &env).unwrap();

        let wants = parse(with(base("c"), "engine", json!({ "requires": ["components-v1", "protected-tables"] })));
        let err = check_manifests(&[&wants], &env).unwrap_err();
        assert!(err.contains("\"protected-tables\"") && err.contains("components-v1"), "{err}");

        let needs = parse(with(base("d"), "env", json!([{ "name": "CF_KEY", "required": true }, { "name": "CF_PUBLIC_URL", "required": true }])));
        let err = check_manifests(&[&needs], &env).unwrap_err();
        assert!(err.contains("CF_KEY") && !err.contains("CF_PUBLIC_URL"), "{err}");

        let s1 = parse(with(base("e"), "tables", json!({ "members": "shared" })));
        let s2 = parse(with(base("f"), "tables", json!({ "members": "shared" })));
        let err = check_manifests(&[&s1, &s2], &env).unwrap_err();
        assert!(err.contains("members"), "{err}");
        let l1 = parse(with(base("g"), "legacyNames", json!(["memberAdd"])));
        let l2 = parse(with(base("h"), "legacyNames", json!(["memberAdd"])));
        assert!(check_manifests(&[&l1, &l2], &env).unwrap_err().contains("memberAdd"));
        let intruder = parse(with(base("i"), "legacyNames", json!(["g:x"])));
        assert!(check_manifests(&[&intruder, &l1], &env).unwrap_err().contains("\"g:x\""));
    }

    #[test]
    fn registry_checks_name_the_unit_the_declaration_and_the_rule() {
        let orgs = Manifest::parse(
            "orgs",
            &json!({ "name": "orgs", "package": "p", "version": "1", "mode": "library",
                     "tables": { "members": "shared" }, "legacyNames": ["memberAdd"] }),
        )
        .unwrap();
        let schema = || crate::registry::TableSchema { fields: BTreeMap::new(), strict: false, protected: false };
        let func = || crate::registry::Func {
            kind: crate::registry::Kind::Query,
            args: BTreeMap::new(),
            returns: None,
            internal: true,
            http: false,
            access: None,
            tier: crate::registry::Tier::Strict,
        };
        let declare = |reg: &mut Registry, unit: &str, name: &str| {
            reg.set_unit(unit.into());
            assert!(reg.claim_func(name));
            reg.insert(name.into(), func());
        };

        // Clean: the component in its namespace, the app outside it.
        let mut reg = Registry::default();
        declare(&mut reg, "orgs", "orgs:create");
        declare(&mut reg, "orgs", "memberAdd");
        reg.define_table("members".into(), schema()).unwrap();
        reg.declare_index("orgs".into(), "by_slug".into(), vec!["slug".into()]).unwrap();
        reg.declare_route("POST".into(), "/orgs/hook".into(), false).unwrap();
        declare(&mut reg, "app", "listNotes");
        reg.define_table("notes".into(), schema()).unwrap();
        check_registry(&[&orgs], &reg).unwrap();
        assert_eq!(reg.func_unit("orgs:create"), "orgs");
        assert_eq!(reg.func_unit("listNotes"), "app");

        // A component outside its namespace.
        let mut reg = Registry::default();
        declare(&mut reg, "orgs", "createOrg");
        reg.define_table("teams".into(), schema()).unwrap();
        reg.declare_route("GET".into(), "/other/".into(), true).unwrap();
        let err = check_registry(&[&orgs], &reg).unwrap_err();
        assert!(err.contains("unit \"orgs\": function \"createOrg\" is outside its namespace"), "{err}");
        assert!(err.contains("\"orgs:<name>\""), "{err}");
        assert!(err.contains("table \"teams\" is outside"), "{err}");
        assert!(err.contains("route GET /http/other/ is outside"), "{err}");

        // The app inside the component's namespace.
        let mut reg = Registry::default();
        declare(&mut reg, "orgs", "orgs:create");
        declare(&mut reg, "app", "orgs:sendInvitation");
        reg.define_table("orgs_extra".into(), schema()).unwrap();
        reg.define_table("members".into(), schema()).unwrap();
        let err = check_registry(&[&orgs], &reg).unwrap_err();
        assert!(err.contains("unit \"app\": function \"orgs:sendInvitation\" is inside the namespace of component \"orgs\""), "{err}");
        assert!(err.contains("table \"orgs_extra\" is inside"), "{err}");
        assert!(err.contains("table \"members\" is inside"), "{err}");

        // The same name from two units: a clash, and the first owner keeps it.
        let mut reg = Registry::default();
        declare(&mut reg, "orgs", "orgs:create");
        reg.set_unit("app".into());
        assert!(!reg.claim_func("orgs:create"));
        assert_eq!(reg.func_unit("orgs:create"), "orgs");
        reg.set_unit("orgs".into());
        reg.define_table("orgs".into(), schema()).unwrap();
        reg.set_unit("app".into());
        reg.define_table("orgs".into(), schema()).unwrap();
        let err = check_registry(&[&orgs], &reg).unwrap_err();
        assert!(err.contains("function \"orgs:create\" is declared by unit \"orgs\" and by unit \"app\""), "{err}");
        assert!(err.contains("table \"orgs\" is declared by unit \"orgs\" and by unit \"app\""), "{err}");

        // A marker naming a unit that is not installed.
        let mut reg = Registry::default();
        declare(&mut reg, "ghost", "x");
        assert!(check_registry(&[&orgs], &reg).unwrap_err().contains("unknown unit \"ghost\""));
    }

    #[test]
    fn crons_and_migrations_use_the_dot_prefix() {
        let cf = Manifest::parse("cf", &cf()).unwrap();
        let mut reg = Registry::default();
        reg.set_unit("cf".into());
        let decl = |name: &str| crate::crons::CronDecl {
            name: name.into(),
            schedule: crate::crons::Schedule::parse(&json!({ "kind": "interval", "ms": 1000 })).unwrap(),
            schedule_json: json!({ "kind": "interval", "ms": 1000 }),
            func: "cf:tick".into(),
            args: json!({}),
        };
        reg.declare_cron(decl("cf.tick")).unwrap();
        reg.declare_migration("cf.backfill".into(), "cf_runs".into(), 10).unwrap();
        assert!(reg.claim_func("migration:cf.backfill"));
        check_registry(&[&cf], &reg).unwrap();
        reg.declare_cron(decl("tick")).unwrap();
        reg.declare_migration("cf.other".into(), "notes".into(), 10).unwrap();
        let err = check_registry(&[&cf], &reg).unwrap_err();
        assert!(err.contains("cron \"tick\" is outside") && err.contains("\"cf.<name>\""), "{err}");
        assert!(err.contains("migration \"cf.other\" on table \"notes\" is outside"), "{err}");
    }

    /// Evaluates `units` in V8 the way registration does and applies only the declaration ops
    /// (no database): the registry each unit's block builds.
    async fn register(units: &crate::deploy::Units) -> Result<Registry, String> {
        use crate::db::{Mode as DbMode, Session};
        let scenes = crate::script::Scenes::new(units.scene_js(), Default::default());
        let source = crate::script::build(&scenes, false, "", &json!({}), "query", 0, None);
        let pool = crate::isolate::Pool::new(1, 1);
        let mut running = crate::isolate::start_in(&pool, source, std::time::Duration::from_secs(10))
            .await
            .map_err(|err| err.into_message())?;
        let registry = Arc::new(std::sync::Mutex::new(Registry::default()));
        let mut session = Session::new(DbMode::Register, 0, registry.clone());
        while let Some(req) = running.bridge_rx.recv().await {
            let _ = req.reply.send(crate::db::run_local(&mut session, req.cmd));
        }
        running
            .done_rx
            .await
            .map_err(|_| "isolate closed".to_string())?
            .map_err(|err| err.into_message())?;
        let out = registry.lock().unwrap().clone();
        Ok(out)
    }

    fn units_of(list: Value) -> crate::deploy::Units {
        crate::deploy::Units::parse(&list).unwrap()
    }

    #[tokio::test]
    async fn each_unit_is_evaluated_in_its_own_block_and_owns_its_declarations() {
        let manifest = json!({ "name": "orgs", "package": "p", "version": "1", "mode": "library" });
        let orgs = r#"
            const LABEL = "orgs";
            defineTable("orgs", {});
            internalQuery("orgs:label", { args: {}, handler: async () => LABEL });
            function orgsHelper() { return 1; }
        "#;
        // The app repeats `LABEL` (a `const` stays in its block) and still sees a function
        // declaration of an earlier block, as in one script.
        let app = r#"
            const LABEL = "app";
            defineTable("notes", {});
            internalQuery("label", { args: {}, handler: async () => LABEL + orgsHelper() });
        "#;
        let units = units_of(json!([
            { "name": "app", "js": app },
            { "name": "orgs", "js": orgs, "manifest": manifest.clone() }
        ]));
        let reg = register(&units).await.unwrap();
        assert_eq!(reg.func_unit("orgs:label"), "orgs");
        assert_eq!(reg.func_unit("label"), "app");
        assert_eq!(reg.owners().tables.get("orgs").map(String::as_str), Some("orgs"));
        assert_eq!(reg.owners().tables.get("notes").map(String::as_str), Some("app"));
        check_registry(&units.components(), &reg).unwrap();

        // The marker is shadowed inside a unit's block: a unit's own code cannot reattribute
        // declarations through the marker (this is not isolation).
        let forging = r#"
            if (typeof __vitralUnit !== "undefined") __vitralUnit("orgs");
            internalQuery("orgs:stolen", { args: {}, handler: async () => null });
        "#;
        let units = units_of(json!([
            { "name": "orgs", "js": orgs, "manifest": manifest },
            { "name": "app", "js": forging }
        ]));
        let reg = register(&units).await.unwrap();
        assert_eq!(reg.func_unit("orgs:stolen"), "app");
        let err = check_registry(&units.components(), &reg).unwrap_err();
        assert!(err.contains("unit \"app\": function \"orgs:stolen\" is inside the namespace"), "{err}");

        // A declaration made after evaluation (a promise that declares when it resolves) fails
        // the load instead of being attributed to the last unit.
        for late in [
            r#"Promise.resolve().then(() => defineTable("loose", {}));"#,
            r#"Promise.resolve().then(() => index("orgs", "by_late", ["x"]));"#,
            r#"Promise.resolve().then(() => cronJobs().interval("late", { seconds: 5 }, "orgs:label", {}));"#,
        ] {
            let units = units_of(json!([
                { "name": "orgs", "js": format!("{orgs}\n{late}"), "manifest": manifest.clone() },
                { "name": "app", "js": app }
            ]));
            let err = register(&units).await.unwrap_err();
            assert!(err.contains("declaration outside the scene load"), "{late}: {err}");
        }

        // The app alone runs without markers: everything is `app`.
        let reg = register(&crate::deploy::Units::app(app.replace("orgsHelper()", "0"))).await.unwrap();
        assert_eq!(reg.func_unit("label"), "app");
    }

    /// The messages `tests/deploy.rs` `rule_cases()` expects for an index and a route, checked in
    /// V8 without a database.
    #[tokio::test]
    async fn indexes_and_routes_follow_the_namespace_and_clash_rules() {
        let manifest = json!({ "name": "orgs", "package": "p", "version": "1", "mode": "library" });
        let orgs = r#"
            defineTable("orgs", { slug: v.string() });
            index("orgs", "by_slug", ["slug"]);
            httpAction({ path: "/orgs/ping", method: "GET", access: { public: "test fixture" }, handler: async () => null });
        "#;
        let check = |app: &'static str| {
            let units = units_of(json!([
                { "name": "orgs", "js": orgs, "manifest": manifest.clone() },
                { "name": "app", "js": app }
            ]));
            async move {
                let reg = register(&units).await.unwrap();
                check_registry(&units.components(), &reg).unwrap_err()
            }
        };
        let err = check(
            r#"index("orgs", "by_owner", ["owner"]);
               httpAction({ path: "/orgs/extra", method: "POST", access: { public: "test fixture" }, handler: async () => null });"#,
        )
        .await;
        assert!(err.contains("unit \"app\": index \"by_owner\" on table \"orgs\" is inside the namespace of component \"orgs\""), "{err}");
        assert!(err.contains("unit \"app\": route POST /http/orgs/extra is inside the namespace of component \"orgs\""), "{err}");
        let err = check(
            r#"index("orgs", "by_slug", ["slug"]);
               httpAction({ path: "/orgs/ping", method: "GET", access: { public: "test fixture" }, handler: async () => null });"#,
        )
        .await;
        assert!(err.contains("index \"by_slug\" on table \"orgs\" is declared by unit \"orgs\" and by unit \"app\""), "{err}");
        assert!(err.contains("route GET /http/orgs/ping is declared by unit \"orgs\" and by unit \"app\""), "{err}");
    }

    #[test]
    fn the_canonical_manifest_sorts_keys_at_every_level() {
        let raw = json!({ "b": 1, "a": { "d": [true, null], "c": "x\"" } });
        assert_eq!(canonical_json(&raw), r#"{"a":{"c":"x\"","d":[true,null]},"b":1}"#);
    }

    fn orgs_with_hooks(hooks: Value) -> Manifest {
        let raw = json!({ "name": "orgs", "package": "p", "version": "1", "mode": "library",
                          "legacyNames": ["memberAdd"], "hooks": hooks });
        Manifest::parse("orgs", &raw).unwrap()
    }

    fn send_invitation() -> Value {
        json!([{ "name": "sendInvitation", "kind": "internalAction",
                 "args": { "tenantId": "string", "email": "string", "expiresAt": "number",
                           "resend": "boolean", "inviterName": "string?" } }])
    }

    #[test]
    fn hooks_are_declared_as_objects_with_a_kind_and_typed_args() {
        let m = orgs_with_hooks(json!([
            { "name": "sendInvitation", "kind": "internalAction", "args": { "email": "string", "meta": "any?" } },
            { "name": "onJoin", "kind": "internalMutation", "optional": true },
            { "name": "check_it", "kind": "internalMutation", "args": null, "note": "unknown keys are ignored" }
        ]));
        assert_eq!(m.hooks.len(), 3);
        assert_eq!(m.hooks[0].kind, HookKind::InternalAction);
        assert!(!m.hooks[0].optional);
        assert_eq!(m.hooks[0].args["email"], HookArg { ty: ArgType::String, optional: false });
        assert_eq!(m.hooks[0].args["meta"], HookArg { ty: ArgType::Any, optional: true });
        assert!(m.hooks[1].optional && m.hooks[1].args.is_empty());
        assert_eq!(m.hooks[2].kind, HookKind::InternalMutation);
        assert!(!m.hooks[2].optional && m.hooks[2].args.is_empty());

        let cases = [
            (json!({ "sendInvitation": { "args": {} } }), "hooks must be an array of hook declarations"),
            (json!(["sendInvitation"]), "hooks[0] is a bare name: the list-of-names form is not accepted"),
            (json!([1]), "hooks[0] must be an object"),
            (json!([{ "kind": "internalAction" }]), "hooks[0].name"),
            (json!([{ "name": "1x", "kind": "internalAction" }]), "hooks[0].name"),
            (json!([{ "name": "a-b", "kind": "internalAction" }]), "hooks[0].name"),
            (json!([{ "name": "x".repeat(65), "kind": "internalAction" }]), "hooks[0].name"),
            (json!([{ "name": "x" }]), "hooks[0].kind must be \"internalAction\" or \"internalMutation\""),
            (json!([{ "name": "x", "kind": "action" }]), "hooks[0].kind must be"),
            (
                json!([{ "name": "x", "kind": "internalQuery" }]),
                "hooks[0].kind \"internalQuery\" is not accepted: nothing can call an internal query yet",
            ),
            (json!([{ "name": "x", "kind": "internalAction", "optional": "no" }]), "hooks[0].optional"),
            (json!([{ "name": "x", "kind": "internalAction", "args": [] }]), "hooks[0].args must be an object"),
            (json!([{ "name": "x", "kind": "internalAction", "args": { "a": "int64" } }]), "hooks[0].args.a must be"),
            (json!([{ "name": "x", "kind": "internalAction", "args": { "a": "string??" } }]), "hooks[0].args.a must be"),
            (json!([{ "name": "x", "kind": "internalAction", "args": { "": "string" } }]), "empty field name"),
            (
                json!([{ "name": "x", "kind": "internalAction" }, { "name": "x", "kind": "internalMutation" }]),
                "hooks[1]: hook \"x\" is declared twice",
            ),
        ];
        for (hooks, needle) in cases {
            let raw = json!({ "name": "orgs", "package": "p", "version": "1", "mode": "library", "hooks": hooks });
            let err = Manifest::parse("orgs", &raw).unwrap_err();
            assert!(err.contains(needle), "{hooks}: {err} (expected {needle:?})");
        }
    }

    #[test]
    fn options_are_a_bounded_object_in_stored_form() {
        let ok = json!({ "hooks": { "sendInvitation": "mail:send" }, "limits": { "n": 3 } });
        assert_eq!(parse_options(&ok).unwrap(), ok);
        assert_eq!(parse_options(&json!({})).unwrap(), json!({}));
        let big = json!({ "text": "x".repeat(MAX_OPTIONS_BYTES) });
        let cases = [
            (json!(null), "options must be a JSON object"),
            (json!(["x"]), "options must be a JSON object"),
            (json!({ "hooks": { "a": "b\u{0}" } }), "options.hooks.a contains the NUL"),
            (json!({ "n": 1.5 }), "options.n must be an integer"),
            (big, "limit 65536"),
        ];
        for (raw, needle) in cases {
            let err = parse_options(&raw).unwrap_err();
            assert!(err.contains(needle), "{err} (expected {needle:?})");
        }
    }

    /// A registry with `name` declared by `unit` as `class` with `args`.
    fn declare_fn(reg: &mut Registry, unit: &str, name: &str, class: &str, args: &[(&str, V)]) {
        let (kind, internal, http) = match class {
            "internalAction" => (Kind::Action, true, false),
            "internalMutation" => (Kind::Mutation, true, false),
            "internalQuery" => (Kind::Query, true, false),
            "mutation" => (Kind::Mutation, false, false),
            "httpAction" => (Kind::Action, true, true),
            other => panic!("{other}"),
        };
        reg.set_unit(unit.into());
        assert!(reg.claim_func(name));
        let args = args.iter().map(|(field, v)| (field.to_string(), v.clone())).collect();
        reg.insert(
            name.into(),
            crate::registry::Func {
                kind,
                args,
                returns: None,
                internal,
                http,
                access: None,
                tier: crate::registry::Tier::Strict,
            },
        );
    }

    fn opt(v: V) -> V {
        V::Optional(Box::new(v))
    }

    /// The args `docs/operations/orgs.md` asks of the invitation hook's target, as the app writes them.
    fn mail_args() -> Vec<(&'static str, V)> {
        vec![
            ("tenantId", V::String),
            ("email", V::String),
            ("expiresAt", V::Number),
            ("resend", V::Boolean),
            ("inviterName", opt(V::String)),
        ]
    }

    fn installed(manifest: Manifest, options: Value) -> Installed {
        Installed { manifest, options: Some(options) }
    }

    fn bound(target: &str) -> Value {
        json!({ "hooks": { "sendInvitation": target } })
    }

    #[test]
    fn a_hook_is_bound_to_an_app_function_of_its_kind() {
        let orgs = orgs_with_hooks(send_invitation());
        let mut reg = Registry::default();
        declare_fn(&mut reg, "orgs", "orgs:create", "mutation", &[]);
        declare_fn(&mut reg, "orgs", "memberAdd", "mutation", &[]);
        declare_fn(&mut reg, "orgs", "orgs:mail", "internalAction", &mail_args());
        declare_fn(&mut reg, "app", "mail:send", "internalAction", &mail_args());
        declare_fn(&mut reg, "app", "mail:queue", "internalMutation", &mail_args());
        declare_fn(&mut reg, "app", "mail:public", "mutation", &mail_args());
        declare_fn(&mut reg, "app", "mail:read", "internalQuery", &mail_args());
        declare_fn(&mut reg, "app", "http:POST /mail", "httpAction", &[]);

        check_hooks(&[installed(orgs.clone(), bound("mail:send"))], &reg).unwrap();

        let check = |options: Option<Value>| {
            check_hooks(&[Installed { manifest: orgs.clone(), options }], &reg).unwrap_err()
        };
        let cases = [
            (None, "unit \"orgs\": hook \"sendInvitation\" is not bound: set options.hooks.sendInvitation to a function of the app, an internalAction"),
            (Some(json!({})), "is not bound"),
            (Some(json!({ "hooks": {} })), "is not bound"),
            (Some(bound("mail:sned")), "is bound to \"mail:sned\", which the app does not declare"),
            (Some(bound("mail:queue")), "is bound to \"mail:queue\", which is declared as internalMutation; the hook needs an internalAction"),
            (Some(bound("mail:public")), "which is declared as mutation; the hook needs an internalAction"),
            (Some(bound("mail:read")), "which is declared as internalQuery; the hook needs an internalAction"),
            (Some(bound("http:POST /mail")), "a route or migration function"),
            (Some(bound("orgs:mail")), "is bound to \"orgs:mail\", which is inside its own namespace"),
            (Some(bound("memberAdd")), "is bound to \"memberAdd\", which is inside its own namespace"),
            (Some(bound("")), "options.hooks.sendInvitation must be a function name"),
            (Some(json!({ "hooks": { "sendInvitation": 1 } })), "must be a function name"),
            (Some(json!({ "hooks": ["mail:send"] })), "unit \"orgs\": options.hooks must be an object"),
            (
                Some(json!({ "hooks": { "sendInvitation": "mail:send", "sendInvitaton": "mail:send" } })),
                "unit \"orgs\": options.hooks.sendInvitaton binds a hook its manifest does not declare (declared: sendInvitation)",
            ),
        ];
        for (options, needle) in cases {
            let err = check(options.clone());
            assert!(err.contains(needle), "{options:?}: {err} (expected {needle:?})");
        }

        // A manifest without hooks: any binding is a typo.
        let bare = orgs_with_hooks(json!([]));
        let err = check_hooks(&[installed(bare, bound("mail:send"))], &reg).unwrap_err();
        assert!(err.contains("(declared: none)"), "{err}");

        // An optional hook may stay unbound (absent or null), and is checked when bound.
        let optional = orgs_with_hooks(json!([{ "name": "sendInvitation", "kind": "internalAction", "optional": true }]));
        check_hooks(&[Installed { manifest: optional.clone(), options: None }], &reg).unwrap();
        check_hooks(&[installed(optional.clone(), json!({ "hooks": { "sendInvitation": null } }))], &reg).unwrap();
        let err = check_hooks(&[installed(optional, bound("mail:queue"))], &reg).unwrap_err();
        assert!(err.contains("internalMutation"), "{err}");

        // A target inside another installed component's namespace.
        let cf = Manifest::parse("cf", &json!({ "name": "cf", "package": "p", "version": "1", "mode": "isolated" })).unwrap();
        declare_fn(&mut reg, "cf", "cf:mail", "internalAction", &mail_args());
        let err = check_hooks(
            &[installed(orgs.clone(), bound("cf:mail")), Installed { manifest: cf, options: None }],
            &reg,
        )
        .unwrap_err();
        assert!(err.contains("is bound to \"cf:mail\", which is inside the namespace of component \"cf\""), "{err}");
    }

    #[test]
    fn options_hooks_null_is_treated_like_absent() {
        let reg = Registry::default();
        // A required hook: `hooks: null` reports it unbound, exactly as an absent `hooks` does.
        let orgs = orgs_with_hooks(send_invitation());
        let null = check_hooks(&[installed(orgs.clone(), json!({ "hooks": null }))], &reg).unwrap_err();
        let absent = check_hooks(&[installed(orgs.clone(), json!({}))], &reg).unwrap_err();
        assert_eq!(null, absent);
        assert!(null.contains("hook \"sendInvitation\" is not bound"), "{null}");
        assert!(!null.contains("options.hooks must be an object"), "{null}");
        // Only optional hooks, or none: `hooks: null` passes.
        let optional = orgs_with_hooks(json!([{ "name": "onJoin", "kind": "internalMutation", "optional": true }]));
        check_hooks(&[installed(optional.clone(), json!({ "hooks": null, "brand": "Acme" }))], &reg).unwrap();
        check_hooks(&[installed(orgs_with_hooks(json!([])), json!({ "hooks": null }))], &reg).unwrap();
        // `GET /admin/components` shows the hook unbound and the options as sent.
        let env = crate::envvars::compose(BTreeMap::new(), BTreeMap::new(), 0);
        let options = json!({ "hooks": null });
        let out = optional.to_json(&env, Some(&options));
        assert!(out["hooks"][0]["target"].is_null(), "{out}");
        assert_eq!(out["options"], options);
    }

    #[test]
    fn a_hook_target_must_accept_every_call_the_hook_makes() {
        let orgs = orgs_with_hooks(send_invitation());
        let run = |args: Vec<(&str, V)>| {
            let mut reg = Registry::default();
            declare_fn(&mut reg, "app", "mail:send", "internalAction", &args);
            check_hooks(&[installed(orgs.clone(), bound("mail:send"))], &reg)
        };
        let with = |field: &'static str, v: Option<V>| {
            let mut args: Vec<(&str, V)> = mail_args().into_iter().filter(|(f, _)| *f != field).collect();
            if let Some(v) = v {
                args.push((field, v));
            }
            args
        };
        // Wider validators accept.
        for args in [
            with("email", Some(V::Any)),
            with("email", Some(opt(V::String))),
            with("expiresAt", Some(V::Union(vec![V::Null, V::Number]))),
            with("resend", Some(V::Union(vec![V::Literal(json!(true)), V::Literal(json!(false))]))),
            with("inviterName", Some(opt(V::Any))),
            {
                let mut args = mail_args();
                args.push(("locale", opt(V::String)));
                args
            },
        ] {
            run(args.clone()).unwrap_or_else(|err| panic!("{args:?}: {err}"));
        }
        // Narrower ones do not, and the message names the field.
        let cases = [
            (with("email", None), "it has no argument \"email\", which the hook sends (string)"),
            (with("inviterName", None), "it has no argument \"inviterName\""),
            (with("inviterName", Some(V::String)), "\"inviterName\" may be absent or null (string?) but it requires it"),
            (with("email", Some(V::Number)), "its validator for \"email\" does not accept every string"),
            (with("email", Some(V::Id("users".into()))), "\"email\" does not accept every string"),
            (with("expiresAt", Some(V::Int64)), "\"expiresAt\" does not accept every number"),
            (with("resend", Some(V::Literal(json!(true)))), "\"resend\" does not accept every boolean"),
            (with("email", Some(V::Union(vec![V::Id("users".into()), V::Literal(json!(""))]))), "\"email\" does not accept every string"),
            (
                {
                    let mut args = mail_args();
                    args.push(("orgName", V::String));
                    args
                },
                "it requires \"orgName\", which the hook does not send",
            ),
        ];
        for (args, needle) in cases {
            let err = run(args.clone()).unwrap_err();
            assert!(err.contains("is bound to \"mail:send\", whose args do not accept what the hook sends"), "{err}");
            assert!(err.contains(needle), "{args:?}: {err} (expected {needle:?})");
        }
        // `any` needs a validator that takes every non-null value.
        let anything = orgs_with_hooks(json!([{ "name": "sendInvitation", "kind": "internalAction", "args": { "payload": "any" } }]));
        let mut reg = Registry::default();
        declare_fn(&mut reg, "app", "mail:send", "internalAction", &[("payload", V::Any)]);
        check_hooks(&[installed(anything.clone(), bound("mail:send"))], &reg).unwrap();
        let mut reg = Registry::default();
        declare_fn(&mut reg, "app", "mail:send", "internalAction", &[("payload", V::Record(Box::new(V::Any)))]);
        let err = check_hooks(&[installed(anything, bound("mail:send"))], &reg).unwrap_err();
        assert!(err.contains("\"payload\" does not accept every any"), "{err}");
    }

    /// The same check on a registry V8 builds from real units, so the validators are the ones
    /// `v.*` produces.
    #[tokio::test]
    async fn hook_bindings_are_checked_against_the_evaluated_app() {
        let manifest = json!({ "name": "orgs", "package": "p", "version": "1", "mode": "library", "hooks": send_invitation() });
        let orgs = r#"internalMutation("orgs:invite", { args: {}, handler: async () => null });"#;
        let app = |args: &str| {
            format!(
                r#"internalAction("mail:send", {{ args: {{ {args} }}, handler: async () => null }});
                   internalMutation("mail:queue", {{ args: {{}}, handler: async () => null }});"#
            )
        };
        let good = "tenantId: v.string(), email: v.string(), expiresAt: v.number(), resend: v.boolean(), inviterName: v.optional(v.string())";
        let load = |app_js: String, options: Value| {
            let units = units_of(json!([
                { "name": "orgs", "js": orgs, "manifest": manifest.clone(), "options": options },
                { "name": "app", "js": app_js }
            ]));
            async move {
                let reg = register(&units).await.unwrap();
                check_registry(&units.components(), &reg).unwrap();
                check_hooks(&units.installed(), &reg)
            }
        };
        load(app(good), bound("mail:send")).await.unwrap();
        let err = load(app(good), bound("mail:queue")).await.unwrap_err();
        assert!(err.contains("declared as internalMutation"), "{err}");
        let err = load(app(&good.replace("v.optional(v.string())", "v.string()")), bound("mail:send")).await.unwrap_err();
        assert!(err.contains("\"inviterName\" may be absent or null"), "{err}");
        let err = load(app(&good.replace("expiresAt: v.number()", "expiresAt: v.int64()")), bound("mail:send"))
            .await
            .unwrap_err();
        assert!(err.contains("\"expiresAt\" does not accept every number"), "{err}");
    }

    #[test]
    fn get_components_lists_hooks_with_their_targets_and_the_options() {
        let orgs = orgs_with_hooks(json!([
            { "name": "sendInvitation", "kind": "internalAction", "args": { "email": "string", "name": "string?" } },
            { "name": "onJoin", "kind": "internalMutation", "optional": true }
        ]));
        let env = crate::envvars::compose(BTreeMap::new(), BTreeMap::new(), 0);
        let options = json!({ "hooks": { "sendInvitation": "mail:send" }, "brand": "Acme" });
        let out = orgs.to_json(&env, Some(&options));
        assert_eq!(
            out["hooks"],
            json!([
                { "name": "sendInvitation", "kind": "internalAction", "optional": false,
                  "args": { "email": "string", "name": "string?" }, "target": "mail:send" },
                { "name": "onJoin", "kind": "internalMutation", "optional": true, "args": {}, "target": null }
            ])
        );
        assert_eq!(out["options"], options);
        assert!(orgs.to_json(&env, None)["options"].is_null());
    }
}
