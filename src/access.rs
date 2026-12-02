//! `access` of a public function: who can call it, checked by the engine before the handler.
//!
//! This module is the Rust half: it parses and validates the declaration when scenes are loaded
//! (`db::register_in`), and builds the startup warning or error (`report`, `apply`). The check at
//! call time runs in the JS prelude (`script.rs`: `__gate`, `__httpGate`, `__member`), with the same
//! `members` read as `ctx.auth.requireMember`, so that read joins the call's
//! read set (the subscription is recomputed if the member loses the row).
//!
//! **One rule, two parsers.** `parse` (here) and `__policyOf` (JS) accept the same shapes.
//! The JS parser throws on any shape it does not know: if they ever disagree, the scene does not load
//! (fails closed). If you change one, change the other.
//!
//! **`system` skips the gate.** A job, a cron, or a migration arrives with a null identity and its
//! call comes from scene code, same as an internal function. HTTP and WebSocket always
//! carry a key or a JWT (and an httpAction without a credential, `{"$anonymous":true}`), so nothing
//! from outside arrives with a null identity. A new path that called a public function without identity
//! would pass the gate unseen: do not add one without reviewing this.
//!
//! The mode (`VITRAL_ACCESS`) is stored on each `Engine`, not in a global: tests start
//! many engines in one process.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::registry::{Func, Registry, V};

/// Error of an idempotent replay of a `{ custom }` mutation: its only rule is in the handler and
/// the replay does not run it, so there is nothing to check the caller against and the stored result is not delivered. The
/// key stays (the mutation does not run twice). `client/vitral.ts` (`REPLAY_CUSTOM`) repeats this
/// text to mark it `maybeApplied`: if you change one, change the other.
pub const REPLAY_CUSTOM: &str = "replay not available: custom access";

/// The error of a call to a public function that declares no `access` where that is refused
/// (a client's action call, and any call under `VITRAL_ACCESS=enforce`; the prelude throws the same text).
pub const NOT_DECLARED: &str = "access not declared";

/// What happens to a public function (`query`, `mutation`, `action`, `httpAction`) without `access`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A warning at startup; the function runs as before.
    Warn,
    /// Startup fails.
    Enforce,
}

impl Mode {
    /// `VITRAL_ACCESS`: unset (or empty) or `warn` → `Warn`; `enforce` → `Enforce`.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var("VITRAL_ACCESS") {
            Ok(text) => Self::parse(&text),
            Err(std::env::VarError::NotPresent) => Ok(Self::Warn),
            Err(_) => Err("VITRAL_ACCESS is not valid text (warn or enforce)".into()),
        }
    }

    fn parse(text: &str) -> Result<Self, String> {
        match text.trim() {
            "" | "warn" => Ok(Self::Warn),
            "enforce" => Ok(Self::Enforce),
            other => Err(format!("VITRAL_ACCESS={other:?} is not valid: use warn or enforce")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Enforce => "enforce",
        }
    }

    pub fn is_enforce(self) -> bool {
        self == Self::Enforce
    }
}

/// Table read by `"member"`, `"admin"`, `{ role }` and `{ member }` without `table`.
/// It is the same default as `__member` in `script.rs` (`o.table || "members"`).
pub const MEMBERS_TABLE: &str = "members";

/// `member: { table, userField, role }`: the scene's own memberships table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemberOpts {
    pub table: Option<String>,
    pub user_field: Option<String>,
    pub role: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Access {
    /// A member of the tenant (`members` by default); with `role`, holding one of those tokens.
    Member(MemberOpts),
    /// Member with the `admin` or `owner` role.
    Admin,
    /// Member with one of those roles.
    Role(Vec<String>),
    /// `tenantId` is the caller's `tokenIdentifier`.
    SelfTenant,
    /// A user with a JWT (or the project-wide key).
    User,
    /// A server key.
    Server,
    /// Only the project-wide key.
    Project,
    /// Opened on purpose, with the reason.
    Public(String),
    /// The guard lives in the handler, with the reason.
    Custom(String),
}

impl Access {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Member(_) => "member",
            Self::Admin => "admin",
            Self::Role(_) => "role",
            Self::SelfTenant => "self",
            Self::User => "user",
            Self::Server => "server",
            Self::Project => "project",
            Self::Public(_) => "public",
            Self::Custom(_) => "custom",
        }
    }

    /// The modes that read or compare the `tenantId` in the arguments.
    pub fn needs_tenant(&self) -> bool {
        matches!(self, Self::Member(_) | Self::Admin | Self::Role(_) | Self::SelfTenant)
    }

    /// What `vitral access check` shows next to the mode: the reason, the roles, or `-`.
    pub fn detail(&self) -> String {
        let roles = |roles: &[String]| format!("{roles:?}");
        match self {
            Self::Public(reason) | Self::Custom(reason) => reason.clone(),
            Self::Role(list) => roles(list),
            Self::Member(MemberOpts { role: Some(list), .. }) => roles(list),
            _ => "-".to_string(),
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Public(r) | Self::Custom(r) => Some(r),
            _ => None,
        }
    }

    /// Modes whose gate can run on its own (without the handler) with the current identity: the
    /// check of an idempotent replay. `Public` has nothing to check and `Custom` has no rule
    /// to run (its replay is rejected, `REPLAY_CUSTOM`).
    pub fn has_gate_rule(&self) -> bool {
        !matches!(self, Self::Public(_) | Self::Custom(_))
    }

    /// Table the gate reads to authorize, with the exact name from the declaration.
    ///
    /// `"member"`, `"admin"`, and `{ role }` read [`MEMBERS_TABLE`]. `{ member: { table } }` reads
    /// that string, or [`MEMBERS_TABLE`] if `table` is omitted. The rest do not read a table. It is
    /// not trimmed, not case-folded, and not Unicode-normalized: it is the text the
    /// prelude uses for `db.query`. A `requireMember(tenant, { table })` that exists only in the
    /// handler does not go through here: the registry does not see it.
    pub fn authorization_table(&self) -> Option<&str> {
        match self {
            Self::Member(opts) => Some(opts.table.as_deref().unwrap_or(MEMBERS_TABLE)),
            Self::Admin | Self::Role(_) => Some(MEMBERS_TABLE),
            Self::SelfTenant
            | Self::User
            | Self::Server
            | Self::Project
            | Self::Public(_)
            | Self::Custom(_) => None,
        }
    }

    /// The policy as `__policyOf` builds it in the prelude (`{ mode, role, table, userField }`).
    /// Each call carries it in its entry and the prelude compares it with the one its scene built: if
    /// `access` depends on something that changes without going through Rust (`process.env` after `vitral env set`),
    /// the call fails instead of applying a rule the engine did not validate.
    pub fn policy_json(&self) -> Value {
        use serde_json::json;
        match self {
            Self::Member(opts) => json!({
                "mode": "member", "role": opts.role, "table": opts.table, "userField": opts.user_field,
            }),
            Self::Admin => json!({ "mode": "member", "role": ["admin", "owner"], "table": null, "userField": null }),
            Self::Role(roles) => json!({ "mode": "member", "role": roles, "table": null, "userField": null }),
            Self::SelfTenant => json!({ "mode": "self" }),
            Self::User => json!({ "mode": "user" }),
            Self::Server => json!({ "mode": "server" }),
            Self::Project => json!({ "mode": "project" }),
            Self::Public(_) => json!({ "mode": "public" }),
            Self::Custom(_) => json!({ "mode": "custom" }),
        }
    }
}

/// The policy the engine expects the prelude to apply when calling `func` from outside: `None` for
/// what has no gate (internal functions). A public function or route (`httpAction`) without
/// `access` is `{ mode: "none" }`.
pub fn expected_policy(func: &Func) -> Option<Value> {
    let gated = func.http || !func.internal;
    if !gated {
        return None;
    }
    Some(match &func.access {
        Some(access) => access.policy_json(),
        None => serde_json::json!({ "mode": "none" }),
    })
}

/// The whole policy the prelude's gate applies to a function that has no handler in the scene (a
/// Node action): `expected_policy` plus what `__policyOf` derives from the arguments. Absent fields
/// are left out, not `null`: the gate tests `role !== undefined`, and `__policyOf` leaves them
/// undefined.
pub fn standalone_policy(func: &Func) -> Option<Value> {
    let mut policy = expected_policy(func)?;
    if let Some(fields) = policy.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    policy["hasTenant"] = Value::Bool(func.args.contains_key("tenantId"));
    Some(policy)
}

const SHAPES: &str = "\"member\", \"admin\", \"self\", \"user\", \"server\", \"project\", \
    { role: [...] }, { member: { table, userField, role } }, { public: \"reason\" } or { custom: \"reason\" }";

fn roles_of(raw: &Value, what: &str) -> Result<Vec<String>, String> {
    let items: Vec<&Value> = match raw {
        Value::String(_) => vec![raw],
        Value::Array(items) => items.iter().collect(),
        _ => return Err(format!("access: {what} must be a string or an array of strings")),
    };
    if items.is_empty() {
        return Err(format!("access: {what} cannot be empty"));
    }
    items
        .into_iter()
        .map(|item| match item.as_str() {
            Some(role) if !role.is_empty() && !role.contains(',') => Ok(role.to_string()),
            _ => Err(format!(
                "access: {what} takes non-empty strings with no comma (a comma separates tokens in the role field)"
            )),
        })
        .collect()
}

fn reason_of(raw: &Value, mode: &str) -> Result<String, String> {
    match raw.as_str() {
        Some(reason) if crate::access_lint::reason_ok(reason) => Ok(reason.to_string()),
        _ => Err(format!(
            "access: {{ {mode}: \"reason\" }} needs a reason of at least 8 letters or digits"
        )),
    }
}

fn name_of(raw: &Value, key: &str) -> Result<Option<String>, String> {
    match raw {
        Value::Null => Ok(None),
        Value::String(text) if !text.is_empty() => Ok(Some(text.clone())),
        _ => Err(format!("access: member.{key} is a non-empty string")),
    }
}

/// Reads the scene declaration. Any shape that is not in `SHAPES` is an error, including a bare
/// `"public"` or `"custom"` (no reason) and too many keys.
pub fn parse(raw: &Value) -> Result<Access, String> {
    match raw {
        Value::String(text) => match text.as_str() {
            "member" => Ok(Access::Member(MemberOpts::default())),
            "admin" => Ok(Access::Admin),
            "self" => Ok(Access::SelfTenant),
            "user" => Ok(Access::User),
            "server" => Ok(Access::Server),
            "project" => Ok(Access::Project),
            "public" | "custom" => Err(format!(
                "access: a bare \"{text}\" is not valid; write {{ {text}: \"reason\" }}"
            )),
            other => Err(format!("access: unknown mode {other:?}; valid values are {SHAPES}")),
        },
        Value::Object(map) if map.len() == 1 => {
            let (key, value) = map.iter().next().expect("one element");
            match key.as_str() {
                "role" => Ok(Access::Role(roles_of(value, "role")?)),
                "public" => Ok(Access::Public(reason_of(value, "public")?)),
                "custom" => Ok(Access::Custom(reason_of(value, "custom")?)),
                "member" => {
                    let Value::Object(opts) = value else {
                        return Err("access: member carries { table?, userField?, role? }".into());
                    };
                    if let Some(extra) = opts.keys().find(|k| !matches!(k.as_str(), "table" | "userField" | "role")) {
                        return Err(format!("access: member.{extra} does not exist (valid: table, userField, role)"));
                    }
                    Ok(Access::Member(MemberOpts {
                        table: opts.get("table").map(|t| name_of(t, "table")).transpose()?.flatten(),
                        user_field: opts.get("userField").map(|t| name_of(t, "userField")).transpose()?.flatten(),
                        role: match opts.get("role") {
                            None | Some(Value::Null) => None,
                            Some(role) => Some(roles_of(role, "member.role")?),
                        },
                    }))
                }
                other => Err(format!("access: the key {other:?} does not exist; valid keys are {SHAPES}")),
            }
        }
        _ => Err(format!("access is not valid; use {SHAPES}")),
    }
}

/// Load-time rules for a declaration (in both `warn` and `enforce`). `internal` and `http` come from the
/// registry: an `httpAction` is registered as internal but still has a gate.
pub fn validate(
    name: &str,
    access: &Access,
    internal: bool,
    http: bool,
    args: &BTreeMap<String, V>,
) -> Result<(), String> {
    if http {
        return match access {
            Access::Public(_) | Access::User | Access::Project => Ok(()),
            Access::Server => Err(format!(
                "{name}: access \"server\" on an httpAction has no tenant (there are no args) and would only let \
                 a project-wide key through; use \"project\""
            )),
            other => Err(format!(
                "{name}: an httpAction does not accept access {:?}: it has no args, no tenant, and no db. \
                 Use {{ public: \"reason\" }} (signed webhook), \"user\" or \"project\"",
                other.label()
            )),
        };
    }
    if internal {
        return Err(format!(
            "{name}: an internal function has no gate; remove access (the declaration would give a false sense of security)"
        ));
    }
    if access.needs_tenant() && !matches!(args.get("tenantId"), Some(V::String)) {
        return Err(format!(
            "{name}: access {:?} requires a mandatory `tenantId: v.string()` in args (the tenant comes from there)",
            access.label()
        ));
    }
    Ok(())
}

/// What startup reports about the public functions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Public function without `access`: (name, class, whether it takes `tenantId`).
    pub missing: Vec<(String, &'static str, bool)>,
    /// How many functions declare each mode.
    pub by_mode: BTreeMap<&'static str, usize>,
    /// `public` and `custom` with their reason: (name, mode, reason).
    pub open: Vec<(String, &'static str, String)>,
    /// One row per public function, in name order: what `vitral access check` lists.
    pub rows: Vec<Row>,
}

/// A public function in the `vitral access check` listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub name: String,
    /// `query`, `mutation`, `httpAction` or `action`.
    pub kind: &'static str,
    /// The declared mode; `None` is `MISSING`: no `access`.
    pub mode: Option<&'static str>,
    /// The reason (`public`, `custom`), the roles, or the suggestion of what to write if it is missing.
    pub detail: String,
}

fn kind_label(func: &Func) -> &'static str {
    if func.http { "httpAction" } else { func.kind.as_str() }
}

pub fn report(registry: &Registry) -> Report {
    let mut out = Report::default();
    for (name, func) in registry.funcs() {
        if func.internal && !func.http {
            continue;
        }
        let has_tenant = func.args.contains_key("tenantId");
        out.rows.push(Row {
            name: name.clone(),
            kind: kind_label(func),
            mode: func.access.as_ref().map(Access::label),
            detail: match &func.access {
                None => missing_hint(kind_label(func), has_tenant).to_string(),
                Some(access) => access.detail(),
            },
        });
        match &func.access {
            None => out.missing.push((name.clone(), kind_label(func), has_tenant)),
            Some(access) => {
                *out.by_mode.entry(access.label()).or_insert(0) += 1;
                if let Some(reason) = access.reason() {
                    out.open.push((name.clone(), access.label(), reason.to_string()));
                }
            }
        }
    }
    out
}

fn missing_hint(kind: &str, has_tenant: bool) -> &'static str {
    if kind == "httpAction" {
        "add access: { public: \"reason\" } if it is a signed webhook (the handler checks the signature), or \"user\" or \"project\""
    } else if has_tenant {
        "it takes tenantId; if its handler already calls requireMember(args.tenantId), add access: \"member\""
    } else {
        "if a user credential is enough, add access: \"user\"; if it is open on purpose, access: { public: \"reason\" }"
    }
}

impl Report {
    fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (name, kind, has_tenant) in &self.missing {
            lines.push(format!("{name} ({kind}) does not declare access: {}", missing_hint(kind, *has_tenant)));
        }
        lines
    }
}

/// Applies the mode: in `Warn` it writes the warning and the summary to stderr; in `Enforce` it returns an error
/// if anything is missing (with every function, not just the first) and otherwise writes the summary.
pub fn apply(report: &Report, mode: Mode) -> Result<(), String> {
    let problems = report.lines();
    if mode.is_enforce() && !problems.is_empty() {
        return Err(format!(
            "VITRAL_ACCESS=enforce: {} public function(s) without valid access:\n  - {}",
            problems.len(),
            problems.join("\n  - ")
        ));
    }
    for line in &problems {
        eprintln!("vitral: access: {line}");
    }
    if !report.by_mode.is_empty() || !problems.is_empty() {
        let modes: Vec<String> = report.by_mode.iter().map(|(m, n)| format!("{m}={n}")).collect();
        eprintln!(
            "vitral: access ({}): {}{}",
            mode.as_str(),
            if modes.is_empty() { "no function declares access".to_string() } else { modes.join(" ") },
            if report.missing.is_empty() { String::new() } else { format!(" · without access={}", report.missing.len()) },
        );
    }
    for (name, mode, reason) in &report.open {
        eprintln!("vitral: access: {name} is {mode}: {reason}");
    }
    Ok(())
}

impl Report {
    /// Is there anything `vitral access check --strict` would reject? A function without `access`.
    pub fn has_problems(&self) -> bool {
        !self.missing.is_empty()
    }

    /// The `vitral access check` listing: one line per public function,
    /// `<name>\t<class>\t<mode|MISSING>\t<reason or suggestion>`, and the summary by mode. With `github`
    /// it adds a `::warning title=access::…` line for each missing one (CI annotates it on the job).
    pub fn render(&self, github: bool) -> String {
        let mut out = String::new();
        for row in &self.rows {
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                one_line(&row.name),
                row.kind,
                row.mode.unwrap_or("MISSING"),
                one_line(&row.detail)
            ));
        }
        let modes: Vec<String> = self.by_mode.iter().map(|(m, n)| format!("{m}={n}")).collect();
        out.push_str(&format!(
            "summary: {} public functions · {} · without access={}\n",
            self.rows.len(),
            if modes.is_empty() { "no mode declared".to_string() } else { modes.join(" ") },
            self.missing.len(),
        ));
        if github {
            for row in self.rows.iter().filter(|row| row.mode.is_none()) {
                out.push_str(&format!(
                    "::warning title=access::{}\n",
                    github_escape(&format!("{} does not declare access: {}", one_line(&row.name), one_line(&row.detail)))
                ));
            }
        }
        out
    }
}

/// A scene name or reason does not split the listing or open a new line (which CI might
/// read as a workflow command).
fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
}

/// The text of a GitHub Actions workflow command cannot contain `%`, CR or LF unescaped.
fn github_escape(text: &str) -> String {
    text.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

/// `vitral access check`: loads the scenes in `dir` the way startup does, but in `Warn` and without
/// starting listeners, workers, or an HTTP server, and returns what each public function declares, with
/// a suggestion (text to paste, from `access_lint::suggest`) for those that are missing one. It needs the database
/// like `codegen`: the registry runs in a transaction and `process.env` comes from the `env` table.
pub async fn check_dir(pool: &sqlx::PgPool, dir: &std::path::Path) -> Result<Report, String> {
    use std::sync::{Arc, Mutex};

    crate::db::apply_schema(pool).await?;
    let env = crate::envvars::load(pool).await?;
    let scenes = Arc::new(crate::script::Scenes::new(crate::script::load_dir(dir)?, env));
    scenes.set_access_enforce(false);
    let registry = Arc::new(Mutex::new(Registry::default()));
    let isolates = crate::isolate::Pool::with_fanout(1, 1, 1);
    crate::subscribe::register_scenes(pool, &isolates, &scenes, &registry).await?;
    let mut report = {
        let registry = registry.lock().map_err(|_| "registry lock poisoned".to_string())?;
        if registry.is_empty() {
            return Err(format!("no function was registered in {}", dir.display()));
        }
        report(&registry)
    };
    let suggestions = crate::access_lint::suggest_dir(dir)?;
    for row in report.rows.iter_mut().filter(|row| row.mode.is_none()) {
        if let Some(text) = suggestions.get(&row.name) {
            row.detail = text.clone();
        }
    }
    report.rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(report)
}

/// Tokens of a `role` field: split on commas, with no `trim` (`"admin, owner"` is not `owner`),
/// and an empty token does not count. A `role` that is not a string has no tokens. This is the same rule as
/// the console's `parseRoles` and `__hasRole` in the prelude.
pub fn role_tokens(role: &Value) -> Vec<&str> {
    match role.as_str() {
        Some(text) => text.split(',').filter(|t| !t.is_empty()).collect(),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::registry::{Kind, parse_args_schema};

    fn node_func(access: Access) -> Func {
        let mut args = BTreeMap::new();
        args.insert("tenantId".to_string(), V::String);
        Func {
            kind: Kind::Action,
            args,
            returns: None,
            internal: false,
            http: false,
            access: Some(access),
            tier: crate::registry::Tier::Node,
        }
    }

    #[test]
    fn standalone_policy_has_no_null_fields() {
        for access in [
            Access::Member(MemberOpts::default()),
            Access::Member(MemberOpts { role: Some(vec!["editor".into()]), ..MemberOpts::default() }),
            Access::Admin,
            Access::Role(vec!["editor".into()]),
            Access::SelfTenant,
            Access::User,
            Access::Server,
            Access::Project,
        ] {
            let policy = standalone_policy(&node_func(access.clone())).unwrap();
            let fields = policy.as_object().unwrap();
            assert!(fields.values().all(|v| !v.is_null()), "{access:?}: {policy}");
            assert_eq!(fields["hasTenant"], json!(true));
        }
        // No `role` key at all: the prelude's gate reads an absent role as "any member".
        let member = standalone_policy(&node_func(Access::Member(MemberOpts::default()))).unwrap();
        assert_eq!(member, json!({"mode": "member", "hasTenant": true}));
    }

    #[test]
    fn mode_is_parsed_from_text() {
        assert_eq!(Mode::parse("").unwrap(), Mode::Warn);
        assert_eq!(Mode::parse("warn").unwrap(), Mode::Warn);
        assert_eq!(Mode::parse("enforce").unwrap(), Mode::Enforce);
        let err = Mode::parse("Enforce").unwrap_err();
        assert!(err.contains("VITRAL_ACCESS"), "{err}");
    }

    #[test]
    fn parse_accepts_every_shape() {
        assert_eq!(parse(&json!("member")).unwrap(), Access::Member(MemberOpts::default()));
        assert_eq!(parse(&json!("admin")).unwrap(), Access::Admin);
        assert_eq!(parse(&json!("self")).unwrap(), Access::SelfTenant);
        assert_eq!(parse(&json!("user")).unwrap(), Access::User);
        assert_eq!(parse(&json!("server")).unwrap(), Access::Server);
        assert_eq!(parse(&json!("project")).unwrap(), Access::Project);
        assert_eq!(parse(&json!({"role": "editor"})).unwrap(), Access::Role(vec!["editor".into()]));
        assert_eq!(
            parse(&json!({"role": ["a", "b"]})).unwrap(),
            Access::Role(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            parse(&json!({"member": {"table": "team", "userField": "uid", "role": ["editor"]}})).unwrap(),
            Access::Member(MemberOpts {
                table: Some("team".into()),
                user_field: Some("uid".into()),
                role: Some(vec!["editor".into()])
            })
        );
        assert_eq!(parse(&json!({"member": {}})).unwrap(), Access::Member(MemberOpts::default()));
        assert_eq!(
            parse(&json!({"public": "signed webhook"})).unwrap(),
            Access::Public("signed webhook".into())
        );
        assert_eq!(
            parse(&json!({"custom": "save in the handler"})).unwrap(),
            Access::Custom("save in the handler".into())
        );
    }

    #[test]
    fn parse_rejects_invalid_shapes() {
        for bad in [
            json!("public"),
            json!("custom"),
            json!("Member"),
            json!("owner"),
            json!(true),
            json!(null),
            json!(["member"]),
            json!({}),
            json!({"role": []}),
            json!({"role": ""}),
            json!({"role": "a,b"}),
            json!({"role": ["a", 3]}),
            json!({"role": 3}),
            json!({"public": "corto"}),
            json!({"public": ""}),
            json!({"public": true}),
            json!({"custom": "!!! ... ---"}),
            json!({"role": "a", "public": "reason too long"}),
            json!({"member": "x"}),
            json!({"member": {"tables": "x"}}),
            json!({"member": {"table": ""}}),
            json!({"member": {"role": []}}),
            json!({"admin": true}),
        ] {
            assert!(parse(&bad).is_err(), "should have failed: {bad}");
        }
    }

    #[test]
    fn validate_applies_load_rules() {
        // The kind does not matter: a public query, mutation or action follows the same rules.
        let ok = |a: Access, _kind: Kind, internal, http, args: &BTreeMap<String, V>| validate("f", &a, internal, http, args);
        // Tenant modes require a mandatory `tenantId: v.string()`.
        let strict = parse_args_schema(&json!({ "tenantId": {"t": "string"} })).unwrap();
        assert!(ok(Access::Admin, Kind::Query, false, false, &strict).is_ok());
        let optional = parse_args_schema(&json!({ "tenantId": {"t": "optional", "inner": {"t": "string"}} })).unwrap();
        assert!(ok(Access::Admin, Kind::Query, false, false, &optional).is_err());
        assert!(ok(Access::SelfTenant, Kind::Mutation, false, false, &BTreeMap::new()).is_err());
        let number = parse_args_schema(&json!({ "tenantId": {"t": "number"} })).unwrap();
        assert!(ok(Access::Member(MemberOpts::default()), Kind::Query, false, false, &number).is_err());
        // Modes that do not read a tenant are valid without one.
        assert!(ok(Access::User, Kind::Query, false, false, &BTreeMap::new()).is_ok());
        assert!(ok(Access::Public("reason too long".into()), Kind::Query, false, false, &optional).is_ok());
        // An internal function does not carry access; a public action does, like a mutation.
        assert!(ok(Access::User, Kind::Mutation, true, false, &strict).is_err());
        assert!(ok(Access::User, Kind::Action, true, false, &strict).is_err());
        assert!(ok(Access::User, Kind::Action, false, false, &strict).is_ok());
        assert!(ok(Access::Admin, Kind::Action, false, false, &BTreeMap::new()).is_err());
        // httpAction: only public, user and project; `server` has no tenant and suggests `project`.
        let err = ok(Access::Server, Kind::Action, true, true, &BTreeMap::new()).unwrap_err();
        assert!(err.contains("project"), "{err}");
        assert!(ok(Access::User, Kind::Action, true, true, &BTreeMap::new()).is_ok());
        assert!(ok(Access::Project, Kind::Action, true, true, &BTreeMap::new()).is_ok());
        assert!(ok(Access::Public("signed webhook".into()), Kind::Action, true, true, &BTreeMap::new()).is_ok());
        for bad in [Access::Admin, Access::SelfTenant, Access::Role(vec!["a".into()]), Access::Custom("reason too long".into()), Access::Member(MemberOpts::default())] {
            assert!(ok(bad, Kind::Action, true, true, &BTreeMap::new()).is_err());
        }
    }

    #[test]
    fn role_tokens_splits_on_commas() {
        assert_eq!(role_tokens(&json!("admin,member")), vec!["admin", "member"]);
        assert_eq!(role_tokens(&json!("admin, owner")), vec!["admin", " owner"]);
        assert!(role_tokens(&json!("")).is_empty());
        assert!(role_tokens(&json!(",,")).is_empty());
        assert!(role_tokens(&json!(7)).is_empty());
        assert!(role_tokens(&Value::Null).is_empty());
    }
}
