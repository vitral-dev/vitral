//! Data-browser write contract. Types, table policy, and pure validation.
//!
//! The `POST /admin/data/tables/{table}/writes` route lives in [`crate::databrowse`]. This module
//! does not write `documents` and does not open a transaction. The route calls [`validate_write`]
//! before mutating.
//!
//! The policy ([`table_policy`]) is consulted by the catalog, by reads, and by this validation.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::databrowse::{ApiError, ErrorCode};
use crate::registry::Registry;
use crate::sqlread;

/// What the browser can do with a table, by name.
///
/// `redacted` is the Vitral Auth redacted view (`_auth.users`, `_auth.sessions`,
/// [`crate::auth_redacted::TABLES`]). A write treats it the same as `read_only`:
/// [`ErrorCode::ProtectedTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableAccess {
    Hidden,
    ReadOnly,
    Redacted,
    Normal,
}

/// Hidden prefix of the `_auth` area. Case-sensitive: `_Auth` does not match.
///
/// The full set is this prefix plus the physical `auth_*` names
/// ([`crate::auth_area::is_reserved_document_table`]). It is read by [`is_hidden_table`]
/// (catalog, read-by-name, and write) and by the SQL the browser builds for
/// `_documents`. The `vitral_read._documents` view is not changed.
pub const HIDDEN_TABLE_PREFIX: &str = crate::auth_area::RESERVED_PREFIX;

/// `members`, every table a loaded function names for authorization, and every
/// `defineTable(…, { protected: true })`.
///
/// It comes from this call's `registry`. There is no cache: a reload that changes the
/// functions is visible on the next query. The name is the declaration
/// string, compared with `==`: no case folding, no trimming, and no
/// Unicode normalization. A `requireMember` that exists only in the handler is not included.
pub fn protected_tables(registry: &Registry) -> BTreeSet<String> {
    let mut names = BTreeSet::from([crate::access::MEMBERS_TABLE.to_string()]);
    for (_, func) in registry.funcs() {
        let Some(table) = func.access.as_ref().and_then(crate::access::Access::authorization_table) else {
            continue;
        };
        names.insert(table.to_string());
    }
    for (name, schema) in registry.tables() {
        if schema.protected {
            names.insert(name.clone());
        }
    }
    names
}

/// `_auth` area: the `_auth` prefix and the engine's physical names.
///
/// Wins over [`protected_tables`]: an access table with one of those names
/// stays hidden (it is omitted from the catalog) and writes are still denied.
pub fn is_hidden_table(name: &str) -> bool {
    crate::auth_area::is_reserved_document_table(name)
}

/// `members` and the registry's authorization tables are read-only even when
/// they have no `defineTable` (the same rule applies to `access.member.table`). So is
/// a table declared with `defineTable(…, { protected: true })`.
/// The two redacted-view names are checked before the hidden prefix: the rest
/// of `_auth*` stays hidden.
pub fn table_policy(name: &str, registry: &Registry) -> TableAccess {
    if crate::auth_redacted::is_table(name) {
        TableAccess::Redacted
    } else if is_hidden_table(name) {
        TableAccess::Hidden
    } else if protected_tables(registry).contains(name) {
        TableAccess::ReadOnly
    } else {
        TableAccess::Normal
    }
}

/// Hides or protects before looking at the operations. `Normal` continues.
fn reject_policy(policy: TableAccess) -> Result<(), ApiError> {
    match policy {
        TableAccess::Hidden => Err(ApiError::new(ErrorCode::UnknownTable, "unknown table")),
        TableAccess::ReadOnly | TableAccess::Redacted => Err(protected_table()),
        TableAccess::Normal => Ok(()),
    }
}

/// Table a batch is validated against. The registry catalog says whether it is declared
/// and whether it has a vector index. `replace` is denied when `has_vector_index` is true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTarget {
    pub name: String,
    pub declared: bool,
    pub has_vector_index: bool,
    /// What [`table_policy`] said for `name` with this call's registry.
    /// [`write_target`] fills it. This is not a process-wide cache.
    pub access: TableAccess,
}

pub fn write_target(name: &str, registry: &Registry) -> WriteTarget {
    WriteTarget {
        name: name.to_string(),
        declared: registry.table(name).is_some(),
        has_vector_index: !registry.fields_for(name).1.is_empty(),
        access: table_policy(name, registry),
    }
}

/// Cap on the number of operations in a batch.
pub const MAX_WRITE_OPS: usize = 500;
/// Cap on the `POST …/writes` body, separate from the 64 KiB cap on reads.
pub const MAX_WRITE_BODY_BYTES: usize = 1024 * 1024;
/// Cap on a field name, in bytes. The same as a Postgres identifier.
pub const MAX_FIELD_NAME_BYTES: usize = 63;

/// Contract order. `capabilities.writeOps` emits it when writes are turned on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteOpKind {
    Patch,
    Insert,
    Delete,
    Replace,
}

/// The contract's four operations, in [`WriteOpKind`] order.
pub const WRITE_OP_KINDS: [WriteOpKind; 4] = [
    WriteOpKind::Patch,
    WriteOpKind::Insert,
    WriteOpKind::Delete,
    WriteOpKind::Replace,
];

/// What the catalog announces. `writes` follows the `VITRAL_DATA_BROWSER_WRITES` switch
/// (off by default). `version` is true: `GET` of a row already returns `version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EngineCapabilities {
    pub writes: bool,
    /// Empty when the switch is off. It is serialized even when empty.
    pub write_ops: Vec<WriteOpKind>,
    pub version: bool,
}

/// `1`, `true`, `on`, or `yes`, case-insensitive. Anything else is off.
pub fn writes_enabled() -> bool {
    match std::env::var("VITRAL_DATA_BROWSER_WRITES") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        Err(_) => false,
    }
}

pub fn engine_capabilities() -> EngineCapabilities {
    let writes = writes_enabled();
    EngineCapabilities {
        writes,
        write_ops: if writes { WRITE_OP_KINDS.to_vec() } else { Vec::new() },
        version: true,
    }
}

/// Body of `POST …/writes`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteRequest {
    pub ops: Vec<WriteOp>,
}

/// One operation. `expectedVersion` is required on `patch` and `replace`, and optional on `delete`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum WriteOp {
    #[serde(rename_all = "camelCase")]
    Patch {
        id: String,
        expected_version: i64,
        #[serde(default)]
        set: Map<String, Value>,
        #[serde(default)]
        unset: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Insert { document: Map<String, Value> },
    #[serde(rename_all = "camelCase")]
    Delete {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_version: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    Replace {
        id: String,
        expected_version: i64,
        document: Map<String, Value>,
    },
}

/// Batch response. The write route fills `results`, `commit`, and `auditId`.
///
/// `version` of each result: 1 on an insert; the stored version after a patch or
/// replace (expectedVersion + 1 when it is accepted); the version of the deleted row on a delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteResponse {
    pub results: Vec<WriteResult>,
    pub commit: u64,
    pub audit_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteResult {
    pub id: String,
    pub version: i64,
}

/// Validates the batch without touching the database. The order is stable:
///
/// 1. body larger than 1 MiB
/// 2. hidden table (`unknown_table`, also if there are more than 500 ops)
/// 3. read-only or redacted table (`protected_table`, also if there are more than 500 ops)
/// 4. `_documents`
/// 5. a NUL byte in an id, a field name, or a JSON string
/// 6. empty batch
/// 7. more than 500 operations
/// 8. each operation
///
/// `version_conflict`, `already_exists`, `conflict_retry`, `read_only_key`, and
/// `writes_disabled` do not come from here: the write route produces them.
pub fn validate_write(
    target: &WriteTarget,
    request: &WriteRequest,
    body_bytes: usize,
) -> Result<(), ApiError> {
    if body_bytes > MAX_WRITE_BODY_BYTES {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "the body exceeds 1 MiB",
        ));
    }
    reject_policy(target.access)?;
    if target.name == sqlread::ALL_VIEW {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "cannot write to _documents",
        ));
    }
    if text_has_nul(request) {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "the text contains a null byte",
        ));
    }
    if request.ops.is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidRequest, "the batch is empty"));
    }
    if request.ops.len() > MAX_WRITE_OPS {
        return Err(too_many_ops());
    }
    let mut seen = BTreeSet::new();
    for op in &request.ops {
        validate_op(target, op, &mut seen)?;
    }
    Ok(())
}

fn validate_op(
    target: &WriteTarget,
    op: &WriteOp,
    seen: &mut BTreeSet<String>,
) -> Result<(), ApiError> {
    match op {
        WriteOp::Insert { document } => validate_insert(target, document),
        WriteOp::Delete { id, expected_version } => {
            validate_delete(id, *expected_version, seen)
        }
        WriteOp::Patch {
            id,
            expected_version,
            set,
            unset,
        } => validate_patch_op(target, id, *expected_version, set, unset, seen),
        WriteOp::Replace {
            id,
            expected_version,
            document,
        } => validate_replace(target, id, *expected_version, document, seen),
    }
}

fn validate_insert(target: &WriteTarget, document: &Map<String, Value>) -> Result<(), ApiError> {
    require_declared(target)?;
    if document.contains_key("id") {
        return Err(immutable_field("id"));
    }
    if !tenant_ok(document.get("tenantId")) {
        return Err(schema_violation("tenantId"));
    }
    for key in document.keys() {
        if key == "tenantId" {
            continue;
        }
        if !valid_field_name(key) {
            return Err(schema_violation(key));
        }
    }
    Ok(())
}

fn validate_delete(
    id: &str,
    expected_version: Option<i64>,
    seen: &mut BTreeSet<String>,
) -> Result<(), ApiError> {
    remember_id(seen, id)?;
    if let Some(version) = expected_version {
        require_version(version)?;
    }
    Ok(())
}

fn validate_patch_op(
    target: &WriteTarget,
    id: &str,
    expected_version: i64,
    set: &Map<String, Value>,
    unset: &[String],
    seen: &mut BTreeSet<String>,
) -> Result<(), ApiError> {
    require_declared(target)?;
    remember_id(seen, id)?;
    require_version(expected_version)?;
    validate_patch_fields(set, unset)
}

fn validate_replace(
    target: &WriteTarget,
    id: &str,
    expected_version: i64,
    document: &Map<String, Value>,
    seen: &mut BTreeSet<String>,
) -> Result<(), ApiError> {
    require_declared(target)?;
    if target.has_vector_index {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "replace is not available on a table with a vector index",
        ));
    }
    remember_id(seen, id)?;
    require_version(expected_version)?;
    for key in document.keys() {
        check_mutable_field(key)?;
    }
    Ok(())
}

fn require_declared(target: &WriteTarget) -> Result<(), ApiError> {
    if target.declared {
        Ok(())
    } else {
        Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "a table without a schema only allows delete",
        ))
    }
}

fn remember_id(seen: &mut BTreeSet<String>, id: &str) -> Result<(), ApiError> {
    if id.is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidRequest, "id is required"));
    }
    if id.as_bytes().contains(&0) {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "the text contains a null byte",
        ));
    }
    if !seen.insert(id.to_string()) {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "the id is repeated in the batch",
        ));
    }
    Ok(())
}

fn require_version(version: i64) -> Result<(), ApiError> {
    if version >= 1 {
        Ok(())
    } else {
        Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "expectedVersion must be 1 or more",
        ))
    }
}

fn validate_patch_fields(set: &Map<String, Value>, unset: &[String]) -> Result<(), ApiError> {
    for field in crate::registry::SYSTEM_FIELDS {
        if set.contains_key(field) || unset.iter().any(|name| name == field) {
            return Err(immutable_field(field));
        }
    }
    if unset.iter().any(|name| set.contains_key(name)) {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "set and unset name the same field",
        ));
    }
    if set.is_empty() && unset.is_empty() {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            "the change does not modify anything",
        ));
    }
    for key in set.keys() {
        check_field_name(key)?;
    }
    for key in unset {
        check_field_name(key)?;
    }
    Ok(())
}

fn check_mutable_field(name: &str) -> Result<(), ApiError> {
    if crate::registry::SYSTEM_FIELDS.contains(&name) {
        return Err(immutable_field(name));
    }
    check_field_name(name)
}

fn check_field_name(name: &str) -> Result<(), ApiError> {
    if valid_field_name(name) {
        Ok(())
    } else {
        Err(schema_violation(name))
    }
}

fn valid_field_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_FIELD_NAME_BYTES && !name.chars().any(char::is_control)
}

fn tenant_ok(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(text)) => !text.is_empty() && !text.chars().any(char::is_control),
        _ => false,
    }
}

/// `--tenant` rule on keys: 1 to 64 of `[A-Za-z0-9_.-]`. Stricter than [`tenant_ok`].
/// The route and `direct::apply_writes` apply it. [`validate_write`] does not, so the pure contract stays unchanged.
pub fn tenant_id_ok(text: &str) -> bool {
    let count = text.chars().count();
    (1..=64).contains(&count)
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn text_has_nul(request: &WriteRequest) -> bool {
    request.ops.iter().any(op_has_nul)
}

fn op_has_nul(op: &WriteOp) -> bool {
    match op {
        WriteOp::Patch { id, set, unset, .. } => {
            has_nul(id) || unset.iter().any(|name| has_nul(name)) || map_has_nul(set)
        }
        WriteOp::Insert { document } => map_has_nul(document),
        WriteOp::Delete { id, .. } => has_nul(id),
        WriteOp::Replace { id, document, .. } => has_nul(id) || map_has_nul(document),
    }
}

fn map_has_nul(map: &Map<String, Value>) -> bool {
    map.iter().any(|(key, value)| has_nul(key) || value_has_nul(value))
}

fn value_has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => has_nul(text),
        Value::Array(items) => items.iter().any(value_has_nul),
        Value::Object(map) => map_has_nul(map),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn has_nul(text: &str) -> bool {
    text.as_bytes().contains(&0)
}

pub fn schema_violation(path: &str) -> ApiError {
    ApiError::new(
        ErrorCode::SchemaViolation,
        format!("the document does not satisfy the schema: {path}"),
    )
    .with_path(path)
}

pub fn immutable_field(field: &str) -> ApiError {
    ApiError::new(ErrorCode::ImmutableField, format!("cannot change {field}"))
}

pub fn too_many_ops() -> ApiError {
    ApiError::new(ErrorCode::TooManyOps, "there are more than 500 operations")
}

pub fn read_only_key() -> ApiError {
    ApiError::new(ErrorCode::ReadOnlyKey, "the key is read-only")
}

pub fn writes_disabled() -> ApiError {
    ApiError::new(ErrorCode::WritesDisabled, "writes are turned off")
}

pub fn protected_table() -> ApiError {
    ApiError::new(ErrorCode::ProtectedTable, "the table is protected")
}

pub fn version_conflict(op_index: u32, current_version: i64) -> ApiError {
    ApiError::new(ErrorCode::VersionConflict, "the version does not match")
        .with_op_index(op_index)
        .with_current_version(current_version)
}

pub fn already_exists() -> ApiError {
    ApiError::new(ErrorCode::AlreadyExists, "already exists")
}

pub fn conflict_retry() -> ApiError {
    ApiError::new(ErrorCode::ConflictRetry, "retry the batch")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{Access, MemberOpts};
    use crate::registry::{Func, Kind, TableSchema};
    use std::collections::BTreeMap;
    use serde_json::json;
    use std::path::PathBuf;

    fn plain(name: &str, declared: bool) -> WriteTarget {
        let mut target = write_target(name, &Registry::default());
        target.declared = declared;
        target.has_vector_index = false;
        target
    }

    fn policy(name: &str) -> TableAccess {
        table_policy(name, &Registry::default())
    }

    fn request(text: &str) -> WriteRequest {
        serde_json::from_str(text).unwrap_or_else(|err| panic!("{err}: {text}"))
    }

    fn fail(target: &WriteTarget, text: &str) -> ApiError {
        validate_write(target, &request(text), 1).unwrap_err()
    }

    fn fixture(name: &str) -> String {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("ui/data-browser/contract/fixtures")
            .join(name);
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn policy_by_name() {
        assert_eq!(policy("_auth"), TableAccess::Hidden);
        assert_eq!(policy("_auth.sessions"), TableAccess::Redacted);
        assert_eq!(policy("_auth.users"), TableAccess::Redacted);
        assert_eq!(policy("_auth.Users"), TableAccess::Hidden);
        assert_eq!(policy("_auth.users "), TableAccess::Hidden);
        assert_eq!(policy("_auth.passwords"), TableAccess::Hidden);
        assert_eq!(policy("_authSessions"), TableAccess::Hidden);
        assert_eq!(policy("_Auth"), TableAccess::Normal);
        assert_eq!(policy("auth"), TableAccess::Normal);
        assert_eq!(policy("members"), TableAccess::ReadOnly);
        assert_eq!(policy("Members"), TableAccess::Normal);
        assert_eq!(policy("members_extra"), TableAccess::Normal);
        assert_eq!(policy("deals"), TableAccess::Normal);
        assert_eq!(policy(sqlread::ALL_VIEW), TableAccess::Normal);
        for name in crate::auth_area::exact_reserved_names() {
            assert_eq!(policy(name), TableAccess::Hidden, "{name}");
        }
        assert_eq!(policy("auth_sessions_extra"), TableAccess::Normal);
        assert_eq!(policy("author"), TableAccess::Normal);
        assert_eq!(policy("auth_session"), TableAccess::Normal);
        assert_eq!(policy("Auth_sessions"), TableAccess::Normal);
        assert_ne!(policy("deals"), TableAccess::Redacted);
        assert_eq!(
            reject_policy(TableAccess::Redacted).unwrap_err().code(),
            ErrorCode::ProtectedTable
        );
        assert_eq!(
            reject_policy(TableAccess::Hidden).unwrap_err().code(),
            ErrorCode::UnknownTable
        );
        assert!(reject_policy(TableAccess::Normal).is_ok());
    }

    fn with_access(access: Access) -> Func {
        Func {
            kind: Kind::Query,
            args: BTreeMap::new(),
            returns: None,
            internal: false,
            http: false,
            access: Some(access),
            tier: crate::registry::Tier::Strict,
        }
    }

    fn member_table(table: &str) -> Access {
        Access::Member(MemberOpts {
            table: Some(table.to_string()),
            user_field: Some("uid".into()),
            role: Some(vec!["admin".into()]),
        })
    }

    /// The policy comes from that call's registry. Changing the functions changes
    /// the set, with no cache. The name is exact: a different case or a different Unicode form does not match.
    #[test]
    fn protected_table_comes_from_live_registry() {
        let mut registry = Registry::default();
        assert_eq!(protected_tables(&registry).into_iter().collect::<Vec<_>>(), vec!["members".to_string()]);
        assert_eq!(table_policy("team", &registry), TableAccess::Normal);
        assert_eq!(table_policy("members", &registry), TableAccess::ReadOnly);

        registry.insert("teamQuery".into(), with_access(member_table("team")));
        registry.insert("roleQuery".into(), with_access(member_table("roles")));
        registry.insert("adminQuery".into(), with_access(Access::Admin));
        registry.insert("roleMode".into(), with_access(Access::Role(vec!["owner".into()])));
        registry.insert("plainMember".into(), with_access(Access::Member(MemberOpts::default())));
        registry.insert("selfQuery".into(), with_access(Access::SelfTenant));
        registry.insert("open".into(), with_access(Access::Public("reason too long".into())));
        let mut internal = with_access(member_table("staff"));
        internal.internal = true;
        registry.insert("internalStaff".into(), internal);

        let names = protected_tables(&registry);
        for table in ["members", "team", "roles", "staff"] {
            assert!(names.contains(table), "{table} {names:?}");
            assert_eq!(table_policy(table, &registry), TableAccess::ReadOnly, "{table}");
        }
        // `userField` is not a table. `admin` and `{ role }` read `members`, not a table of their own.
        for table in ["uid", "owner", "admin", "secrets", "deals"] {
            assert!(!names.contains(table), "{table}");
            assert_eq!(table_policy(table, &registry), TableAccess::Normal, "{table}");
        }
        // Exact: case, space, zero-width, NFC/NFD, and a homograph are not the same table.
        let nfc = "caf\u{00e9}";
        let nfd = "cafe\u{0301}";
        assert_ne!(nfc, nfd);
        registry.insert("cafeQuery".into(), with_access(member_table(nfc)));
        assert_eq!(table_policy(nfc, &registry), TableAccess::ReadOnly);
        for lookalike in [
            "Team",
            "TEAM",
            "team ",
            " team",
            "team_extra",
            "team\u{200b}",
            "memb\u{0435}rs",
            "Members",
            nfd,
            "caf\u{0065}\u{0301}",
        ] {
            assert_eq!(table_policy(lookalike, &registry), TableAccess::Normal, "{lookalike:?}");
        }
        // The hidden prefix wins: it does not become `read_only` and is not listed in the catalog.
        registry.insert("authQuery".into(), with_access(member_table("_authTeam")));
        assert_eq!(table_policy("_authTeam", &registry), TableAccess::Hidden);

        let team = write_target("team", &registry);
        assert_eq!(team.access, TableAccess::ReadOnly);
        for body in [
            r#"{"ops":[{"op":"insert","document":{"tenantId":"victim","uid":"iss|them","role":"admin"}}]}"#,
            r#"{"ops":[{"op":"patch","id":"row","expectedVersion":1,"set":{"role":"admin"}}]}"#,
            r#"{"ops":[{"op":"replace","id":"row","expectedVersion":1,"document":{"uid":"iss|them","role":"admin"}}]}"#,
            r#"{"ops":[{"op":"delete","id":"row"}]}"#,
        ] {
            let err = fail(&team, body);
            assert_eq!(err.code(), ErrorCode::ProtectedTable, "{body}");
        }
        let look = write_target("Team", &registry);
        assert_eq!(look.access, TableAccess::Normal);
        assert!(validate_write(&look, &request(r#"{"ops":[{"op":"delete","id":"row"}]}"#), 1).is_ok());
        let inserted = fail(&look, r#"{"ops":[{"op":"insert","document":{"tenantId":"acme"}}]}"#);
        assert_eq!(inserted.code(), ErrorCode::InvalidRequest);
        assert_ne!(inserted.code(), ErrorCode::ProtectedTable);

        registry
            .define_table(
                "notes".into(),
                TableSchema { fields: BTreeMap::new(), strict: false, protected: false },
            )
            .unwrap();
        let notes = write_target("notes", &registry);
        assert!(notes.declared);
        assert_eq!(notes.access, TableAccess::Normal);
        assert!(
            validate_write(
                &notes,
                &request(r#"{"ops":[{"op":"insert","document":{"tenantId":"acme","title":"hola"}}]}"#),
                1,
            )
            .is_ok()
        );

        // If `_documents` is the access table, it stops being the special 400 case.
        registry.insert("docsAuth".into(), with_access(member_table(sqlread::ALL_VIEW)));
        assert_eq!(table_policy(sqlread::ALL_VIEW, &registry), TableAccess::ReadOnly);

        // Another registry does not inherit the set: there is no process-wide cache.
        let fresh = Registry::default();
        assert_eq!(table_policy("team", &fresh), TableAccess::Normal);
        assert_eq!(table_policy("members", &fresh), TableAccess::ReadOnly);
        assert_eq!(table_policy("roles", &fresh), TableAccess::Normal);

        // Rewriting the function releases only that table. The rest stays protected.
        registry.insert("teamQuery".into(), with_access(Access::User));
        assert_eq!(table_policy("team", &registry), TableAccess::Normal);
        assert_eq!(table_policy("roles", &registry), TableAccess::ReadOnly);
        assert_eq!(table_policy("staff", &registry), TableAccess::ReadOnly);
        assert_eq!(table_policy("members", &registry), TableAccess::ReadOnly);
        assert_eq!(table_policy(nfc, &registry), TableAccess::ReadOnly);
    }

    #[test]
    fn declared_protected_table_is_read_only() {
        let schema = |protected| TableSchema { fields: BTreeMap::new(), strict: false, protected };
        let mut registry = Registry::default();
        registry.define_table("orgs_invitations".into(), schema(true)).unwrap();
        registry.define_table("deals".into(), schema(false)).unwrap();
        assert!(protected_tables(&registry).contains("orgs_invitations"));
        assert!(!protected_tables(&registry).contains("deals"));
        assert_eq!(table_policy("orgs_invitations", &registry), TableAccess::ReadOnly);
        let invitations = write_target("orgs_invitations", &registry);
        assert_eq!(invitations.access, TableAccess::ReadOnly);
        for body in [
            r#"{"ops":[{"op":"insert","document":{"tenantId":"org","email":"m@x.test","role":"owner"}}]}"#,
            r#"{"ops":[{"op":"patch","id":"inv","expectedVersion":1,"set":{"role":"owner"}}]}"#,
            r#"{"ops":[{"op":"replace","id":"inv","expectedVersion":1,"document":{"role":"owner"}}]}"#,
            r#"{"ops":[{"op":"delete","id":"inv"}]}"#,
        ] {
            let err = fail(&invitations, body);
            assert_eq!(err.code(), ErrorCode::ProtectedTable, "{body}");
        }
        assert_eq!(table_policy("deals", &registry), TableAccess::Normal);

        // Another declaration of the same name without the option does not reopen it.
        registry.define_table("orgs_invitations".into(), schema(false)).unwrap();
        assert_eq!(table_policy("orgs_invitations", &registry), TableAccess::ReadOnly);
        assert_eq!(write_target("orgs_invitations", &registry).access, TableAccess::ReadOnly);

        // The name is compared exactly.
        assert_eq!(table_policy("Orgs_invitations", &registry), TableAccess::Normal);
        assert_eq!(table_policy("orgs_invitations ", &registry), TableAccess::Normal);
        assert_eq!(table_policy("members", &registry), TableAccess::ReadOnly);
    }

    #[test]
    fn registry_flags_declared_and_vector() {
        let mut registry = Registry::default();
        registry
            .define_table(
                "deals".into(),
                TableSchema {
                    fields: BTreeMap::new(),
                    strict: true,
                    protected: false,
                },
            )
            .unwrap();
        registry
            .declare_vector(
                "deals".into(),
                "embedding".into(),
                3,
                Vec::new(),
                crate::registry::VectorType::Vector,
            )
            .unwrap();
        let deals = write_target("deals", &registry);
        assert!(deals.declared && deals.has_vector_index);
        let notes = write_target("notes", &registry);
        assert!(!notes.declared && !notes.has_vector_index);
        assert_eq!(WRITE_OP_KINDS.len(), 4);
        let caps = engine_capabilities();
        assert!(caps.version);
        assert_eq!(caps.writes, writes_enabled());
        if caps.writes {
            assert_eq!(caps.write_ops, WRITE_OP_KINDS.to_vec());
        } else {
            assert!(caps.write_ops.is_empty());
        }
        assert!(tenant_id_ok("acme"));
        assert!(tenant_id_ok("a.b_c-d"));
        assert!(tenant_id_ok("--"));
        assert!(tenant_id_ok("-"));
        assert!(!tenant_id_ok(""));
        assert!(!tenant_id_ok(" "));
        assert!(!tenant_id_ok("a'b"));
        assert!(!tenant_id_ok("a;b"));
        assert!(!tenant_id_ok("títle"));
        assert!(!tenant_id_ok("$1"));
        assert!(!tenant_id_ok(&"a".repeat(65)));
    }

    #[test]
    fn body_size_empty_batch_and_cap_come_before_operations() {
        let deals = plain("deals", true);
        let one = request(r#"{"ops":[{"op":"delete","id":"a"}]}"#);
        assert!(validate_write(&deals, &one, MAX_WRITE_BODY_BYTES).is_ok());
        let over = validate_write(&deals, &one, MAX_WRITE_BODY_BYTES + 1).unwrap_err();
        assert_eq!(over.code(), ErrorCode::InvalidRequest);
        assert_eq!(over.error.message, "the body exceeds 1 MiB");
        let hidden = plain("_authSessions", true);
        let hidden_err = validate_write(&hidden, &one, MAX_WRITE_BODY_BYTES + 1).unwrap_err();
        assert_eq!(hidden_err.error.message, "the body exceeds 1 MiB");

        let empty = fail(&deals, r#"{"ops":[]}"#);
        assert_eq!(empty.error.message, "the batch is empty");
        let documents = fail(&plain(sqlread::ALL_VIEW, false), r#"{"ops":[]}"#);
        assert_eq!(documents.error.message, "cannot write to _documents");

        let mut ops = Vec::new();
        for index in 0..MAX_WRITE_OPS {
            ops.push(WriteOp::Delete {
                id: format!("d{index}"),
                expected_version: None,
            });
        }
        assert!(validate_write(&plain("legacy", false), &WriteRequest { ops: ops.clone() }, 1).is_ok());
        ops.push(WriteOp::Delete {
            id: "extra".into(),
            expected_version: None,
        });
        let many = validate_write(&deals, &WriteRequest { ops: ops.clone() }, 1).unwrap_err();
        assert_eq!(many.code(), ErrorCode::TooManyOps);
        assert_eq!(many.status(), 400);
        let hidden_many = validate_write(&hidden, &WriteRequest { ops: ops.clone() }, 1).unwrap_err();
        assert_eq!(hidden_many.code(), ErrorCode::UnknownTable);
        assert_eq!(hidden_many.error.message, "unknown table");
        let members = validate_write(&plain("members", false), &WriteRequest { ops }, 1).unwrap_err();
        assert_eq!(members.code(), ErrorCode::ProtectedTable);
        assert_eq!(members.status(), 403);
    }

    #[test]
    fn members_is_protected_and_documents_is_not_writable() {
        let members = plain("members", true);
        let err = fail(&members, r#"{"ops":[{"op":"delete","id":"a","expectedVersion":1}]}"#);
        assert_eq!(err.code(), ErrorCode::ProtectedTable);
        assert_eq!(err.error.message, "the table is protected");
        let nul = fail(&members, "{\"ops\":[{\"op\":\"delete\",\"id\":\"a\\u0000\"}]}");
        assert_eq!(nul.code(), ErrorCode::ProtectedTable);
        let documents = fail(
            &plain(sqlread::ALL_VIEW, false),
            r#"{"ops":[{"op":"delete","id":"a"}]}"#,
        );
        assert_eq!(documents.error.message, "cannot write to _documents");
        let nul = fail(
            &plain(sqlread::ALL_VIEW, false),
            "{\"ops\":[{\"op\":\"delete\",\"id\":\"a\\u0000\"}]}",
        );
        assert_eq!(nul.error.message, "cannot write to _documents");
    }

    #[test]
    fn without_schema_only_delete_and_id_does_not_repeat() {
        let legacy = plain("legacy", false);
        let patch = fail(
            &legacy,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"set":{"id":"b"}}]}"#,
        );
        assert_eq!(patch.error.message, "a table without a schema only allows delete");
        let insert = fail(&legacy, r#"{"ops":[{"op":"insert","document":{"tenantId":"acme"}}]}"#);
        assert_eq!(insert.code(), ErrorCode::InvalidRequest);
        assert_eq!(insert.error.message, "a table without a schema only allows delete");
        let replace = fail(
            &plain("legacy", false),
            r#"{"ops":[{"op":"replace","id":"a","expectedVersion":1,"document":{}}]}"#,
        );
        assert_eq!(replace.error.message, "a table without a schema only allows delete");
        let vector_undeclared = WriteTarget {
            name: "legacy".into(),
            declared: false,
            has_vector_index: true,
            access: TableAccess::Normal,
        };
        let still = fail(
            &vector_undeclared,
            r#"{"ops":[{"op":"replace","id":"a","expectedVersion":1,"document":{"id":"x"}}]}"#,
        );
        assert_eq!(still.error.message, "a table without a schema only allows delete");

        assert!(validate_write(&legacy, &request(r#"{"ops":[{"op":"delete","id":"a"}]}"#), 1).is_ok());
        assert!(
            validate_write(
                &legacy,
                &request(r#"{"ops":[{"op":"delete","id":"a","expectedVersion":1}]}"#),
                1
            )
            .is_ok()
        );
        let zero = fail(&legacy, r#"{"ops":[{"op":"delete","id":"a","expectedVersion":0}]}"#);
        assert_eq!(zero.error.message, "expectedVersion must be 1 or more");

        let repeated = fail(
            &legacy,
            r#"{"ops":[{"op":"delete","id":"a"},{"op":"delete","id":"a","expectedVersion":2}]}"#,
        );
        assert_eq!(repeated.error.message, "the id is repeated in the batch");
        let deals = plain("deals", true);
        let across = fail(
            &deals,
            r#"{"ops":[
                {"op":"patch","id":"a","expectedVersion":1,"set":{"title":"x"}},
                {"op":"delete","id":"a"}
            ]}"#,
        );
        assert_eq!(across.error.message, "the id is repeated in the batch");
        let two = request(
            r#"{"ops":[
                {"op":"insert","document":{"tenantId":"acme"}},
                {"op":"insert","document":{"tenantId":"acme","title":"n"}},
                {"op":"patch","id":"a","expectedVersion":1,"set":{"title":"x"}}
            ]}"#,
        );
        assert!(validate_write(&deals, &two, 1).is_ok());
    }

    #[test]
    fn empty_id_null_byte_and_version() {
        let deals = plain("deals", true);
        let empty = fail(&deals, r#"{"ops":[{"op":"delete","id":""}]}"#);
        assert_eq!(empty.error.message, "id is required");
        let nul = fail(&deals, "{\"ops\":[{\"op\":\"delete\",\"id\":\"a\\u0000b\"}]}");
        assert_eq!(nul.error.message, "the text contains a null byte");
        let control = request("{\"ops\":[{\"op\":\"delete\",\"id\":\"a\\nb\"}]}");
        assert!(validate_write(&deals, &control, 1).is_ok());
        let zero = fail(
            &deals,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":0,"set":{"title":"x"}}]}"#,
        );
        assert_eq!(zero.error.message, "expectedVersion must be 1 or more");
        let negative = fail(
            &deals,
            r#"{"ops":[{"op":"replace","id":"a","expectedVersion":-1,"document":{"title":"x"}}]}"#,
        );
        assert_eq!(negative.error.message, "expectedVersion must be 1 or more");
    }

    #[test]
    fn insert_requires_tenant_and_no_id() {
        let deals = plain("deals", true);
        let with_id = fail(
            &deals,
            r#"{"ops":[{"op":"insert","document":{"id":"a","tenantId":"acme"}}]}"#,
        );
        assert_eq!(with_id.code(), ErrorCode::ImmutableField);
        assert_eq!(with_id.error.message, "cannot change id");
        assert!(with_id.error.path.is_none());
        for document in [r#"{}"#, r#"{"tenantId":1}"#, r#"{"tenantId":""}"#, r#"{"tenantId":null}"#] {
            let err = fail(&deals, &format!(r#"{{"ops":[{{"op":"insert","document":{document}}}]}}"#));
            assert_eq!(err.code(), ErrorCode::SchemaViolation, "{document}");
            assert_eq!(err.error.path.as_deref(), Some("tenantId"));
            assert_eq!(err.error.message, "the document does not satisfy the schema: tenantId");
            assert_eq!(err.status(), 400);
        }
        let nul_tenant = fail(
            &deals,
            "{\"ops\":[{\"op\":\"insert\",\"document\":{\"tenantId\":\"a\\u0000b\"}}]}",
        );
        assert_eq!(nul_tenant.code(), ErrorCode::InvalidRequest);
        assert_eq!(nul_tenant.error.message, "the text contains a null byte");
        let newline_tenant = fail(
            &deals,
            "{\"ops\":[{\"op\":\"insert\",\"document\":{\"tenantId\":\"a\\nb\"}}]}",
        );
        assert_eq!(newline_tenant.code(), ErrorCode::SchemaViolation);
        assert_eq!(newline_tenant.error.path.as_deref(), Some("tenantId"));
        assert!(
            validate_write(
                &deals,
                &request(r#"{"ops":[{"op":"insert","document":{"tenantId":"  ","meta":{"id":"dentro"}}}]}"#),
                1
            )
            .is_ok()
        );
        let bad_name = fail(
            &deals,
            "{\"ops\":[{\"op\":\"insert\",\"document\":{\"tenantId\":\"acme\",\"a\\nb\":1}}]}",
        );
        assert_eq!(bad_name.code(), ErrorCode::SchemaViolation);
        assert_eq!(bad_name.error.path.as_deref(), Some("a\nb"));
        assert!(validate_write(&deals, &request(r#"{"ops":[{"op":"insert","document":{"tenantId":"acme"}}]}"#), 1).is_ok());
    }

    #[test]
    fn patch_and_replace_do_not_touch_id_or_tenant() {
        let deals = plain("deals", true);
        let set_id = fail(
            &deals,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"set":{"id":"b","title":"x"}}]}"#,
        );
        assert_eq!(set_id.code(), ErrorCode::ImmutableField);
        assert_eq!(set_id.error.message, "cannot change id");
        let unset_tenant = fail(
            &deals,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"unset":["tenantId"]}]}"#,
        );
        assert_eq!(unset_tenant.error.message, "cannot change tenantId");
        let replace_id = fail(
            &deals,
            r#"{"ops":[{"op":"replace","id":"a","expectedVersion":1,"document":{"id":"b","title":"x"}}]}"#,
        );
        assert_eq!(replace_id.error.message, "cannot change id");
        let replace_tenant = fail(
            &deals,
            r#"{"ops":[{"op":"replace","id":"a","expectedVersion":1,"document":{"tenantId":"acme"}}]}"#,
        );
        assert_eq!(replace_tenant.error.message, "cannot change tenantId");

        let overlap = fail(
            &deals,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"set":{"note":1},"unset":["note"]}]}"#,
        );
        assert_eq!(overlap.error.message, "set and unset name the same field");
        let empty = fail(
            &deals,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1}]}"#,
        );
        assert_eq!(empty.error.message, "the change does not modify anything");
        let immutable_before_overlap = fail(
            &deals,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"set":{"note":1},"unset":["note","id"]}]}"#,
        );
        assert_eq!(immutable_before_overlap.code(), ErrorCode::ImmutableField);

        let long = "a".repeat(64);
        let too_long = fail(
            &deals,
            &format!(r#"{{"ops":[{{"op":"patch","id":"a","expectedVersion":1,"set":{{"{long}":1}}}}]}}"#),
        );
        assert_eq!(too_long.code(), ErrorCode::SchemaViolation);
        assert_eq!(too_long.error.path.as_deref(), Some(long.as_str()));
        let empty_name = fail(
            &deals,
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"unset":[""]}]}"#,
        );
        assert_eq!(empty_name.code(), ErrorCode::SchemaViolation);
        assert_eq!(empty_name.error.path.as_deref(), Some(""));
        assert_eq!(empty_name.error.message, "the document does not satisfy the schema: ");
        let nul_name = fail(
            &deals,
            "{\"ops\":[{\"op\":\"patch\",\"id\":\"a\",\"expectedVersion\":1,\"unset\":[\"a\\u0000b\"]}]}",
        );
        assert_eq!(nul_name.code(), ErrorCode::InvalidRequest);
        assert_eq!(nul_name.error.message, "the text contains a null byte");
        let value_nul = fail(
            &deals,
            "{\"ops\":[{\"op\":\"patch\",\"id\":\"a\",\"expectedVersion\":1,\"set\":{\"title\":\"a\\u0000\"}}]}",
        );
        assert_eq!(value_nul.error.message, "the text contains a null byte");
        let newline = fail(
            &deals,
            "{\"ops\":[{\"op\":\"patch\",\"id\":\"a\",\"expectedVersion\":1,\"set\":{\"a\\nb\":1}}]}",
        );
        assert_eq!(newline.code(), ErrorCode::SchemaViolation);

        let ok_names = request(
            r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"set":{"a b":1,"title":2,"__proto__":3,"note":null,"a.b":{"id":"dentro"}},"unset":["note2","note2"]}]}"#,
        );
        assert!(validate_write(&deals, &ok_names, 1).is_ok());
        let only_set = request(r#"{"ops":[{"op":"patch","id":"a","expectedVersion":2,"set":{"title":"x"}}]}"#);
        assert!(validate_write(&deals, &only_set, 1).is_ok());
        let only_unset = request(r#"{"ops":[{"op":"patch","id":"a","expectedVersion":2,"unset":["note"]}]}"#);
        assert!(validate_write(&deals, &only_unset, 1).is_ok());
        let empty_replace = request(r#"{"ops":[{"op":"replace","id":"a","expectedVersion":2,"document":{}}]}"#);
        assert!(validate_write(&deals, &empty_replace, 1).is_ok());
        let sixty_three = "b".repeat(63);
        let fits = request(&format!(
            r#"{{"ops":[{{"op":"patch","id":"a","expectedVersion":1,"set":{{"{sixty_three}":1}}}}]}}"#
        ));
        assert!(validate_write(&deals, &fits, 1).is_ok());
    }

    #[test]
    fn replace_with_vector_is_denied_before_the_document() {
        let deals = WriteTarget {
            name: "deals".into(),
            declared: true,
            has_vector_index: true,
            access: TableAccess::Normal,
        };
        let clean = fail(
            &deals,
            r#"{"ops":[{"op":"replace","id":"a","expectedVersion":1,"document":{"title":"x"}}]}"#,
        );
        assert_eq!(clean.code(), ErrorCode::InvalidRequest);
        assert_eq!(
            clean.error.message,
            "replace is not available on a table with a vector index"
        );
        let dirty = fail(
            &deals,
            r#"{"ops":[{"op":"replace","id":"a","expectedVersion":0,"document":{"id":"b"}}]}"#,
        );
        assert_eq!(
            dirty.error.message,
            "replace is not available on a table with a vector index"
        );
        let patch = request(r#"{"ops":[{"op":"patch","id":"a","expectedVersion":1,"set":{"title":"x"}}]}"#);
        assert!(validate_write(&deals, &patch, 1).is_ok());
    }

    #[test]
    fn route_constructors_do_not_come_from_validation() {
        let cases = [
            read_only_key(),
            writes_disabled(),
            protected_table(),
            version_conflict(0, 9),
            already_exists(),
            conflict_retry(),
            too_many_ops(),
            schema_violation("title"),
            immutable_field("id"),
        ];
        for err in &cases {
            assert!(err.error.retry_after.is_none());
        }
        assert_eq!(read_only_key().status(), 403);
        assert_eq!(writes_disabled().status(), 403);
        assert_eq!(version_conflict(0, 9).status(), 409);
        assert_eq!(already_exists().status(), 409);
        assert_eq!(conflict_retry().status(), 409);
        assert_eq!(version_conflict(0, 9).error.op_index, Some(0));
        assert_eq!(version_conflict(0, 9).error.current_version, Some(9));
        let deals = plain("deals", true);
        let err = fail(&deals, r#"{"ops":[]}"#);
        assert_ne!(err.code(), ErrorCode::VersionConflict);
        assert_ne!(err.code(), ErrorCode::AlreadyExists);
        assert_ne!(err.code(), ErrorCode::ConflictRetry);
        assert_ne!(err.code(), ErrorCode::ReadOnlyKey);
        assert_ne!(err.code(), ErrorCode::WritesDisabled);
    }

    #[test]
    fn rejects_unknown_fields_and_round_trips_fixtures() {
        assert!(serde_json::from_str::<WriteRequest>(r#"{"ops":[],"extra":1}"#).is_err());
        assert!(
            serde_json::from_str::<WriteOp>(
                r#"{"op":"patch","id":"a","expectedVersion":1,"set":{},"nope":1}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<WriteOp>(r#"{"op":"upsert","id":"a"}"#).is_err());
        assert!(serde_json::from_str::<WriteOp>(r#"{"op":"patch","id":"a"}"#).is_err());
        assert!(
            serde_json::from_str::<WriteOp>(
                r#"{"op":"patch","id":"a","expectedVersion":null,"set":{"title":"x"}}"#
            )
            .is_err()
        );
        let deleted: WriteOp =
            serde_json::from_str(r#"{"op":"delete","id":"a","expectedVersion":null}"#).unwrap();
        assert!(matches!(
            deleted,
            WriteOp::Delete { expected_version: None, .. }
        ));
        assert!(serde_json::from_str::<WriteResponse>(
            r#"{"results":[],"commit":1,"auditId":"a","extra":1}"#
        )
        .is_err());
        let omitted: WriteOp =
            serde_json::from_str(r#"{"op":"patch","id":"a","expectedVersion":1,"set":{"title":"x"}}"#)
                .unwrap();
        let back = serde_json::to_value(&omitted).unwrap();
        assert_eq!(back["unset"], json!([]));
        assert_eq!(back["set"]["title"], "x");

        let text = fixture("writes-request.json");
        let req: WriteRequest = serde_json::from_str(&text).unwrap();
        assert!(validate_write(&plain("deals", true), &req, text.len()).is_ok());
        let vector = WriteTarget {
            name: "deals".into(),
            declared: true,
            has_vector_index: true,
            access: TableAccess::Normal,
        };
        assert!(validate_write(&vector, &req, text.len()).is_err());

        let pairs = [
            ("writes-error-schema-violation.json", schema_violation("tenantId")),
            ("writes-error-immutable-field.json", immutable_field("id")),
            ("writes-error-too-many-ops.json", too_many_ops()),
            ("writes-error-read-only-key.json", read_only_key()),
            ("writes-error-writes-disabled.json", writes_disabled()),
            ("writes-error-protected-table.json", protected_table()),
            ("writes-error-version-conflict.json", version_conflict(0, 9)),
            ("writes-error-already-exists.json", already_exists()),
            ("writes-error-conflict-retry.json", conflict_retry()),
        ];
        for (name, err) in pairs {
            let file: Value = serde_json::from_str(&fixture(name)).unwrap();
            assert_eq!(file, serde_json::to_value(&err).unwrap(), "{name}");
        }
    }
}
