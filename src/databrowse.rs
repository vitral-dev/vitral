//! Data browser: contract, SQL, and `/admin/data/*` routes.
//!
//! Identifiers come from [`ViewMeta`] and are quoted with [`sqlread::quote_ident`]. Every value
//! is passed as `$n`. The routes read with the `<base>_vitral_browser` role (`SET LOCAL ROLE`),
//! inside a read-only transaction. The write contract lives in [`crate::databrowse_write`]:
//! types and validation. `POST /admin/data/tables/{table}/writes` applies that contract.
//! See `docs/operations/data-browser.md`.
//!
//! The caller is the admin token or a live `vak_` (`data:read`, `data:write`, or `auth:admin`).
//! Data scopes see document tables. `auth:admin` sees only the redacted view
//! (`_auth.users`, `_auth.sessions`, [`crate::auth_redacted`]) and cannot write. The
//! `X-Vitral-Actor` header is written only to the log and, on a write, to the audit: it does not authorize.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::StreamExt;
use serde::de::Deserializer;
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::adminkeys::Scope;
use crate::databrowse_write::{
    self, EngineCapabilities, TableAccess, WriteOp, WriteRequest, WriteResponse, WriteResult,
    already_exists, conflict_retry, engine_capabilities, immutable_field, protected_table,
    read_only_key, schema_violation, tenant_id_ok, validate_write, version_conflict, write_target,
    writes_disabled,
};
use crate::direct::{self, AuditStamp, DirectOp, WriteErr};
use crate::registry::Registry;
use crate::sqlread::{self, ColumnType, VKind, ViewColumn, ViewDef, quote_ident};
use crate::subscribe::Engine;

/// Filters for a query, combined with AND.
pub const MAX_FILTERS: usize = 10;
/// Cap on a single value (and on each `in` element), in bytes.
pub const MAX_VALUE_BYTES: usize = 1024;
/// Cap on the number of `in` elements.
pub const MAX_IN_LIST: usize = 100;
/// Accepted page sizes.
pub const PAGE_SIZES: [u16; 4] = [50, 100, 250, 500];
/// Page size when the request has no `limit`.
pub const DEFAULT_PAGE_SIZE: u16 = 100;
/// Text and jsonb values on the page are truncated past this size.
pub const TRUNCATION_BYTES: usize = 10_240;
/// Cap on the sort value stored in the cursor, in bytes.
///
/// `__sort` carries one extra byte ([`SORT_PROBE_BYTES`]) so we can tell when the value does not fit.
pub const MAX_SORT_VALUE_BYTES: usize = 8192;
/// `left(c, N)` of a text `__sort`. One byte longer than the cursor cap.
pub const SORT_PROBE_BYTES: usize = MAX_SORT_VALUE_BYTES + 1;
/// Cap on the opaque cursor, in bytes of the base64url text.
///
/// 32 KiB leaves room for an 8192-byte sort value even when every byte is escaped
/// in JSON (`"`, `\`) and then grows under base64url (about 22 KiB). 16 KiB is
/// enough for unescaped text, but not for that case. The request body is still 64 KiB.
pub const MAX_CURSOR_BYTES: usize = 32 * 1024;
/// An exact count does not go past this number.
pub const EXACT_COUNT_CAP: u64 = 100_000;
/// The subquery reads one extra row to tell whether the cap was reached.
pub const EXACT_COUNT_SCAN_LIMIT: u64 = EXACT_COUNT_CAP + 1;

const CURSOR_VERSION: u64 = 1;

fn default_limit() -> u16 {
    DEFAULT_PAGE_SIZE
}

/// Contract error code. The UI translates by this code, not by the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    UnknownTable,
    UnknownColumn,
    OperatorNotAllowed,
    TooManyFilters,
    ValueTooLong,
    /// The server cannot build `nextCursor`: the sort value is larger than 8192 bytes.
    /// This is not a cursor the client sent.
    SortValueTooLong,
    CursorInvalid,
    CursorMismatch,
    QueryTimeout,
    Busy,
    RowNotFound,
    RowTooLarge,
    NotEnabled,
    Unauthorized,
    Forbidden,
    /// The document does not satisfy the write contract. `path` names the field.
    SchemaViolation,
    /// `id` or `tenantId` in set, unset, or replace, or `id` in an insert.
    ImmutableField,
    /// More than 500 operations in a batch.
    TooManyOps,
    /// The key can read but not write.
    ReadOnlyKey,
    /// Deployment editing is turned off.
    WritesDisabled,
    /// A `read_only` or `redacted` table (`members` today). Also `_auth*` on the route.
    /// `_documents` is 400 `invalid_request`, not this code.
    ProtectedTable,
    /// `expectedVersion` does not match. `opIndex` and `currentVersion` are in the body.
    VersionConflict,
    /// The insert found the id already present.
    AlreadyExists,
    /// The batch collided with another commit.
    ConflictRetry,
    /// COMMIT already succeeded and the public number was not assigned. The change may already have been applied.
    CommitPending,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::UnknownTable => "unknown_table",
            Self::UnknownColumn => "unknown_column",
            Self::OperatorNotAllowed => "operator_not_allowed",
            Self::TooManyFilters => "too_many_filters",
            Self::ValueTooLong => "value_too_long",
            Self::SortValueTooLong => "sort_value_too_long",
            Self::CursorInvalid => "cursor_invalid",
            Self::CursorMismatch => "cursor_mismatch",
            Self::QueryTimeout => "query_timeout",
            Self::Busy => "busy",
            Self::RowNotFound => "row_not_found",
            Self::RowTooLarge => "row_too_large",
            Self::NotEnabled => "not_enabled",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::SchemaViolation => "schema_violation",
            Self::ImmutableField => "immutable_field",
            Self::TooManyOps => "too_many_ops",
            Self::ReadOnlyKey => "read_only_key",
            Self::WritesDisabled => "writes_disabled",
            Self::ProtectedTable => "protected_table",
            Self::VersionConflict => "version_conflict",
            Self::AlreadyExists => "already_exists",
            Self::ConflictRetry => "conflict_retry",
            Self::CommitPending => "commit_pending",
        }
    }

    pub fn http_status(self) -> u16 {
        match self {
            Self::InvalidRequest
            | Self::UnknownColumn
            | Self::OperatorNotAllowed
            | Self::TooManyFilters
            | Self::ValueTooLong
            | Self::CursorInvalid
            | Self::CursorMismatch
            | Self::SchemaViolation
            | Self::ImmutableField
            | Self::TooManyOps => 400,
            Self::SortValueTooLong => 422,
            Self::Unauthorized => 401,
            Self::Forbidden
            | Self::ReadOnlyKey
            | Self::WritesDisabled
            | Self::ProtectedTable => 403,
            Self::UnknownTable | Self::RowNotFound | Self::NotEnabled => 404,
            Self::RowTooLarge => 413,
            Self::Busy => 429,
            Self::VersionConflict | Self::AlreadyExists | Self::ConflictRetry => 409,
            Self::QueryTimeout => 504,
            Self::CommitPending => 500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    /// Field of a `schema_violation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Operation index in a `version_conflict`. Zero is a real index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_index: Option<u32>,
    /// Version the row has in a `version_conflict`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_version: Option<i64>,
}

/// Body `{"error": { code, message, retryAfter? }}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiError {
    pub error: ErrorBody,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: ErrorBody {
                code,
                message: message.into(),
                retry_after: None,
                path: None,
                op_index: None,
                current_version: None,
            },
        }
    }

    pub fn retry_after(mut self, seconds: u64) -> Self {
        self.error.retry_after = Some(seconds);
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.error.path = Some(path.into());
        self
    }

    pub fn with_op_index(mut self, index: u32) -> Self {
        self.error.op_index = Some(index);
        self
    }

    pub fn with_current_version(mut self, version: i64) -> Self {
        self.error.current_version = Some(version);
        self
    }

    pub fn code(&self) -> ErrorCode {
        self.error.code
    }

    pub fn status(&self) -> u16 {
        self.error.code.http_status()
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.error.code.as_str(), self.error.message)
    }
}

impl std::error::Error for ApiError {}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::InvalidRequest, message)
}

fn cursor_invalid() -> ApiError {
    ApiError::new(ErrorCode::CursorInvalid, "invalid cursor")
}

fn cursor_mismatch() -> ApiError {
    ApiError::new(
        ErrorCode::CursorMismatch,
        "the cursor does not match this query",
    )
}

fn value_too_long(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::ValueTooLong, message)
}

fn sort_value_too_long() -> ApiError {
    ApiError::new(
        ErrorCode::SortValueTooLong,
        "the sort value exceeds 8192 bytes",
    )
}

/// SQL type of a `vitral_read` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SqlType {
    Text,
    Numeric,
    Boolean,
    Jsonb,
}

impl SqlType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Numeric => "numeric",
            Self::Boolean => "boolean",
            Self::Jsonb => "jsonb",
        }
    }
}

impl From<ColumnType> for SqlType {
    fn from(value: ColumnType) -> Self {
        match value {
            ColumnType::Text => Self::Text,
            ColumnType::Numeric => Self::Numeric,
            ColumnType::Boolean => Self::Boolean,
            ColumnType::Jsonb => Self::Jsonb,
        }
    }
}

/// Filter operators. The serialized name is the contract name (`starts_with`, `is_null`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    Contains,
    StartsWith,
    IsNull,
    NotNull,
    IsTrue,
    IsFalse,
}

impl FilterOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Neq => "neq",
            Self::Gt => "gt",
            Self::Gte => "gte",
            Self::Lt => "lt",
            Self::Lte => "lte",
            Self::In => "in",
            Self::Contains => "contains",
            Self::StartsWith => "starts_with",
            Self::IsNull => "is_null",
            Self::NotNull => "not_null",
            Self::IsTrue => "is_true",
            Self::IsFalse => "is_false",
        }
    }

    fn needs_value(self) -> bool {
        !matches!(
            self,
            Self::IsNull | Self::NotNull | Self::IsTrue | Self::IsFalse
        )
    }
}

/// Operators allowed for a `sqlType`. The order matches the contract.
pub fn filter_ops(sql_type: SqlType) -> &'static [FilterOp] {
    match sql_type {
        SqlType::Text => &[
            FilterOp::Eq,
            FilterOp::Neq,
            FilterOp::Gt,
            FilterOp::Gte,
            FilterOp::Lt,
            FilterOp::Lte,
            FilterOp::In,
            FilterOp::Contains,
            FilterOp::StartsWith,
            FilterOp::IsNull,
            FilterOp::NotNull,
        ],
        SqlType::Numeric => &[
            FilterOp::Eq,
            FilterOp::Neq,
            FilterOp::Gt,
            FilterOp::Gte,
            FilterOp::Lt,
            FilterOp::Lte,
            FilterOp::In,
            FilterOp::IsNull,
            FilterOp::NotNull,
        ],
        SqlType::Boolean => &[
            FilterOp::IsTrue,
            FilterOp::IsFalse,
            FilterOp::IsNull,
            FilterOp::NotNull,
        ],
        SqlType::Jsonb => &[FilterOp::IsNull, FilterOp::NotNull],
    }
}

pub fn is_sortable(sql_type: SqlType) -> bool {
    !matches!(sql_type, SqlType::Jsonb)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    Asc,
    Desc,
}

impl Dir {
    fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub column: String,
    pub op: FilterOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sort {
    pub column: String,
    pub dir: Dir,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RowsRequest {
    #[serde(default)]
    pub filters: Vec<Filter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<Sort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
}

impl Default for RowsRequest {
    fn default() -> Self {
        Self {
            filters: Vec::new(),
            sort: None,
            tenant_id: None,
            limit: DEFAULT_PAGE_SIZE,
            cursor: None,
            columns: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CountMode {
    Estimate,
    Exact,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CountRequest {
    #[serde(default)]
    pub filters: Vec<Filter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    pub mode: CountMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ColumnInfo {
    pub name: String,
    pub sql_type: SqlType,
    pub kind: VKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_table: Option<String>,
    pub optional: bool,
    pub system: bool,
    pub sortable: bool,
    pub filter_ops: Vec<FilterOp>,
    pub hidden_by_default: bool,
}

impl ColumnInfo {
    pub fn new(
        name: impl Into<String>,
        sql_type: SqlType,
        kind: VKind,
        ref_table: Option<String>,
        optional: bool,
        system: bool,
        hidden_by_default: bool,
    ) -> Self {
        Self {
            name: name.into(),
            sql_type,
            kind,
            ref_table,
            optional,
            system,
            sortable: is_sortable(sql_type),
            filter_ops: filter_ops(sql_type).to_vec(),
            hidden_by_default,
        }
    }
}

/// Catalog column built from what `plan_views` returned.
pub fn column_info(column: &ViewColumn, declared: bool) -> ColumnInfo {
    ColumnInfo::new(
        column.name.clone(),
        SqlType::from(column.column_type),
        column.kind,
        column.ref_table.clone(),
        column.optional,
        column.system,
        declared && column.name == "_doc",
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexInfo {
    pub name: String,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TableInfo {
    pub name: String,
    pub declared: bool,
    pub strict: Option<bool>,
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
    pub estimated_rows: Option<u64>,
    /// Policy from [`crate::databrowse_write::table_policy`]. A hidden table is omitted from the catalog.
    pub access: TableAccess,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TablesResponse {
    pub tables: Vec<TableInfo>,
    pub skipped: Vec<String>,
    pub server_time: String,
    pub capabilities: EngineCapabilities,
}

/// What a `masked` cell hides. The engine only emits `email` (redacted view).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MaskKind {
    Secret,
    Email,
}

/// A cell on a page. `null`, string, and bool are bare; the rest carry `t`.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Text(String),
    Bool(bool),
    Num(String),
    Json(Value),
    Trunc {
        preview: String,
        bytes: u64,
        sql_type: SqlType,
    },
    /// Only the redacted view emits this. `preview` is already masked (`a•••@e•••.com`).
    Masked {
        kind: MaskKind,
        preview: Option<String>,
    },
}

impl Serialize for Cell {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Text(text) => serializer.serialize_str(text),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Num(value) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("t", "num")?;
                map.serialize_entry("v", value)?;
                map.end()
            }
            Self::Json(value) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("t", "json")?;
                map.serialize_entry("v", value)?;
                map.end()
            }
            Self::Trunc {
                preview,
                bytes,
                sql_type,
            } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("t", "trunc")?;
                map.serialize_entry("preview", preview)?;
                map.serialize_entry("bytes", bytes)?;
                map.serialize_entry("sqlType", sql_type)?;
                map.end()
            }
            Self::Masked { kind, preview } => {
                let mut map = serializer.serialize_map(Some(if preview.is_some() { 3 } else { 2 }))?;
                map.serialize_entry("t", "masked")?;
                map.serialize_entry("kind", kind)?;
                if let Some(preview) = preview {
                    map.serialize_entry("preview", preview)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Cell {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        cell_from_value(value).map_err(serde::de::Error::custom)
    }
}

fn cell_from_value(value: Value) -> Result<Cell, String> {
    match value {
        Value::Null => Ok(Cell::Null),
        Value::Bool(value) => Ok(Cell::Bool(value)),
        Value::String(text) => Ok(Cell::Text(text)),
        Value::Number(_) | Value::Array(_) => Err("invalid cell".into()),
        Value::Object(map) => cell_from_object(map),
    }
}

fn cell_from_object(map: Map<String, Value>) -> Result<Cell, String> {
    let tag = match map.get("t") {
        Some(Value::String(tag)) => tag.as_str(),
        _ => return Err("invalid cell".into()),
    };
    let keys = |expect: &[&str]| {
        map.len() == expect.len() && expect.iter().all(|key| map.contains_key(*key))
    };
    match tag {
        "num" if keys(&["t", "v"]) => match map.get("v") {
            Some(Value::String(value)) => Ok(Cell::Num(value.clone())),
            _ => Err("num.v must be a string".into()),
        },
        "json" if keys(&["t", "v"]) => Ok(Cell::Json(map.get("v").cloned().unwrap_or(Value::Null))),
        "trunc" if keys(&["t", "preview", "bytes", "sqlType"]) => {
            let preview = match map.get("preview") {
                Some(Value::String(text)) => text.clone(),
                _ => return Err("trunc.preview must be a string".into()),
            };
            let bytes = match map.get("bytes").and_then(Value::as_u64) {
                Some(bytes) => bytes,
                None => return Err("trunc.bytes must be an integer".into()),
            };
            let sql_type: SqlType =
                serde_json::from_value(map.get("sqlType").cloned().unwrap_or(Value::Null))
                    .map_err(|_| "invalid trunc.sqlType".to_string())?;
            Ok(Cell::Trunc {
                preview,
                bytes,
                sql_type,
            })
        }
        "masked" if keys(&["t", "kind", "preview"]) || keys(&["t", "kind"]) => {
            let kind: MaskKind = serde_json::from_value(map.get("kind").cloned().unwrap_or(Value::Null))
                .map_err(|_| "invalid masked.kind".to_string())?;
            let preview = match map.get("preview") {
                None => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => return Err("masked.preview must be a string".into()),
            };
            Ok(Cell::Masked { kind, preview })
        }
        _ => Err("invalid cell".into()),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DataRow {
    pub id: String,
    pub cells: Vec<Cell>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RowsResponse {
    pub columns: Vec<String>,
    pub rows: Vec<DataRow>,
    pub next_cursor: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RowResponse {
    pub id: String,
    pub tenant_id: String,
    pub values: Map<String, Value>,
    pub bytes: u64,
    /// `documents.version`, read in the same statement as the document.
    pub version: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CountResponse {
    pub value: Option<u64>,
    pub exact: bool,
    pub capped: bool,
}

/// A view already resolved against the catalog. `build_rows_query` does not accept a bare name.
///
/// A declared table comes from [`view_meta_from_def`]. One without `defineTable` comes from
/// [`view_meta_undeclared`], which requires the implicit name: without `"table" = $n` the
/// `_documents` view would return rows from every table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewMeta {
    /// Catalog name. This is the `t` in the cursor.
    pub table: String,
    /// Read schema (`vitral_read` or `<schema>_read`).
    pub schema: String,
    /// View being read (`deals`, or `_documents` if the table is undeclared).
    pub view: String,
    pub columns: Vec<ColumnInfo>,
    pub declared: bool,
    /// Adds `"table" = $n` when reading a table without `defineTable` through `_documents`.
    pub implicit_table: Option<String>,
}

/// View of a table with `defineTable`. Does not add a table predicate: the view already filters.
/// `implicit_table` is `None`. For an undeclared table, see [`view_meta_undeclared`].
pub fn view_meta_from_def(table: &str, schema: &str, def: &ViewDef) -> ViewMeta {
    view_meta(table, schema, def, true, None)
}

/// A table without `defineTable`, read through `_documents`.
///
/// `implicit_table` is required. It is the name bound in `"table" = $n`.
/// There is no default: forgetting it would show documents from every table.
pub fn view_meta_undeclared(
    table: &str,
    schema: &str,
    def: &ViewDef,
    implicit_table: impl Into<String>,
) -> ViewMeta {
    view_meta(table, schema, def, false, Some(implicit_table.into()))
}

fn view_meta(
    table: &str,
    schema: &str,
    def: &ViewDef,
    declared: bool,
    implicit_table: Option<String>,
) -> ViewMeta {
    ViewMeta {
        table: table.to_string(),
        schema: schema.to_string(),
        view: def.name.clone(),
        columns: def
            .columns
            .iter()
            .map(|column| column_info(column, declared))
            .collect(),
        declared,
        implicit_table,
    }
}

/// A bound value. `Numeric` stores the decimal as text so an int64 is not lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Param {
    Text(String),
    Numeric(String),
    Bool(bool),
    TextArray(Vec<String>),
    NumericArray(Vec<String>),
}

/// A query ready to run.
///
/// The handler reads result columns **by position**, not by name. Postgres truncates
/// identifiers to 63 bytes, and an alias (`notes__preview`, `__sort`, `__sort_bytes`)
/// can collide with a view column or with another alias.
///
/// Outer `SELECT` order:
/// 1. Each entry of [`BuiltQuery::columns`], in that order.
///    - `id`: the full text. It is not truncated.
///    - other `text`: value (`NULL` if it exceeds 10240 bytes), preview, `octet_length`.
///    - `numeric`: `column::text`, so the decimal can be read as a `String` without sqlx's decimal feature.
///    - `boolean`: the bool.
///    - `jsonb`: value (`NULL` if `octet_length(c::text)` exceeds 10240), text preview, `octet_length(c::text)`.
/// 2. If `raw_sort`, the sort value used to build `nextCursor`.
///    - `text`: `left(c, 8193)` and, in the next column, `octet_length(c)`.
///    - `numeric`: `c::text`. `boolean`: the bool. Those two do not carry `__sort_bytes`.
/// 3. If `raw_id`, the id, because it is not in the projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltQuery {
    pub sql: String,
    pub params: Vec<Param>,
    /// Response columns, in order. Empty for a count.
    pub columns: Vec<String>,
    /// Sort columns follow at the end of the `SELECT` (see the struct comment).
    pub raw_sort: bool,
    /// There is an `AS "__id"` at the end, with the raw id, because `id` is not projected.
    pub raw_id: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountPlan {
    /// Catalog estimate. Only with no filters and no `tenantId` (`tenantId` counts as a filter).
    Estimate,
    /// `mode` is estimate, but there are filters or a `tenantId`. The response has `value: null`.
    NoEstimate,
    Exact(BuiltQuery),
}

struct Binder {
    params: Vec<Param>,
}

impl Binder {
    fn new() -> Self {
        Self { params: Vec::new() }
    }

    fn push(&mut self, param: Param) -> String {
        self.params.push(param);
        format!("${}", self.params.len())
    }
}

struct ResolvedSort<'a> {
    col: &'a ColumnInfo,
    dir: Dir,
}

fn column<'a>(view: &'a ViewMeta, name: &str) -> Result<&'a ColumnInfo, ApiError> {
    view.columns
        .iter()
        .find(|col| col.name == name)
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::UnknownColumn,
                format!("unknown column: {name}"),
            )
        })
}

fn q_col(col: &ColumnInfo) -> String {
    quote_ident(&col.name)
}

fn validate_limit(limit: u16) -> Result<(), ApiError> {
    if PAGE_SIZES.contains(&limit) {
        Ok(())
    } else {
        Err(invalid("limit must be 50, 100, 250 or 500"))
    }
}

fn resolve_sort<'a>(view: &'a ViewMeta, req: &RowsRequest) -> Result<ResolvedSort<'a>, ApiError> {
    let (name, dir) = match &req.sort {
        Some(sort) => (sort.column.as_str(), sort.dir),
        None => ("id", Dir::Asc),
    };
    let col = column(view, name)?;
    if !col.sortable || !is_sortable(col.sql_type) {
        return Err(invalid(format!(
            "column {} cannot be sorted",
            col.name
        )));
    }
    Ok(ResolvedSort { col, dir })
}

fn resolve_projection<'a>(
    view: &'a ViewMeta,
    req: &RowsRequest,
) -> Result<Vec<&'a ColumnInfo>, ApiError> {
    let projected = match &req.columns {
        None => view
            .columns
            .iter()
            .filter(|col| !col.hidden_by_default)
            .collect::<Vec<_>>(),
        Some(names) if names.is_empty() => return Err(invalid("the projection is empty")),
        Some(names) => {
            let mut out = Vec::with_capacity(names.len());
            for name in names {
                let col = column(view, name)?;
                if out.iter().any(|seen: &&ColumnInfo| seen.name == col.name) {
                    return Err(invalid("repeated column in the projection"));
                }
                out.push(col);
            }
            out
        }
    };
    if projected.is_empty() {
        return Err(invalid("the projection is empty"));
    }
    Ok(projected)
}

fn text_value(value: &Value) -> Result<String, ApiError> {
    let Value::String(text) = value else {
        return Err(invalid("a text column value must be a string"));
    };
    if text.len() > MAX_VALUE_BYTES {
        return Err(value_too_long("the value exceeds 1024 bytes"));
    }
    Ok(text.clone())
}

fn numeric_text(value: &Value) -> Result<String, ApiError> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(integer) = number.as_u64() {
                integer.to_string()
            } else {
                number.to_string()
            }
        }
        _ => {
            return Err(invalid(
                "a numeric column value must be a number or a string",
            ));
        }
    };
    if text.len() > MAX_VALUE_BYTES {
        return Err(value_too_long("the value exceeds 1024 bytes"));
    }
    if !is_numeric_literal(&text) {
        return Err(invalid("invalid number"));
    }
    Ok(text)
}

/// `^-?\d+(\.\d+)?([eE][-+]?\d+)?$`, without the `regex` crate.
fn is_numeric_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    if bytes[0] == b'-' {
        i = 1;
        if i >= bytes.len() {
            return false;
        }
    }
    if !bytes[i].is_ascii_digit() {
        return false;
    }
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        if i >= bytes.len() || !bytes[i].is_ascii_digit() {
            return false;
        }
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        if i >= bytes.len() || !bytes[i].is_ascii_digit() {
            return false;
        }
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    i == bytes.len()
}

/// Escapes `\`, `%`, and `_` for a pattern with `ESCAPE '\'`. The backslash comes first.
fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == '\\' || ch == '%' || ch == '_' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn cmp_sql(
    col: &ColumnInfo,
    op: FilterOp,
    quoted: &str,
    value: &Value,
    binder: &mut Binder,
) -> Result<String, ApiError> {
    let (param, cast) = match col.sql_type {
        SqlType::Text => (Param::Text(text_value(value)?), ""),
        SqlType::Numeric => (Param::Numeric(numeric_text(value)?), "::numeric"),
        SqlType::Boolean | SqlType::Jsonb => return Err(invalid("invalid operator")),
    };
    let ph = binder.push(param);
    let sql = match op {
        FilterOp::Eq => format!("{quoted} = {ph}{cast}"),
        FilterOp::Neq => format!("{quoted} IS DISTINCT FROM {ph}{cast}"),
        FilterOp::Gt => format!("{quoted} > {ph}{cast}"),
        FilterOp::Gte => format!("{quoted} >= {ph}{cast}"),
        FilterOp::Lt => format!("{quoted} < {ph}{cast}"),
        FilterOp::Lte => format!("{quoted} <= {ph}{cast}"),
        FilterOp::In
        | FilterOp::Contains
        | FilterOp::StartsWith
        | FilterOp::IsNull
        | FilterOp::NotNull
        | FilterOp::IsTrue
        | FilterOp::IsFalse => return Err(invalid("invalid operator")),
    };
    Ok(sql)
}

fn like_sql(
    quoted: &str,
    value: &Value,
    contains: bool,
    binder: &mut Binder,
) -> Result<String, ApiError> {
    let ph = binder.push(Param::Text(escape_like(&text_value(value)?)));
    if contains {
        Ok(format!("{quoted} ILIKE '%' || {ph} || '%' ESCAPE '\\'"))
    } else {
        Ok(format!("{quoted} LIKE {ph} || '%' ESCAPE '\\'"))
    }
}

fn in_sql(
    col: &ColumnInfo,
    quoted: &str,
    value: &Value,
    binder: &mut Binder,
) -> Result<String, ApiError> {
    let Value::Array(items) = value else {
        return Err(invalid("in expects a list"));
    };
    if items.is_empty() {
        return Err(invalid("the in list is empty"));
    }
    if items.len() > MAX_IN_LIST {
        return Err(value_too_long("the in-list exceeds 100 elements"));
    }
    let (param, cast) = match col.sql_type {
        SqlType::Text => {
            let mut vals = Vec::with_capacity(items.len());
            for item in items {
                vals.push(text_value(item)?);
            }
            (Param::TextArray(vals), "text")
        }
        SqlType::Numeric => {
            let mut vals = Vec::with_capacity(items.len());
            for item in items {
                vals.push(numeric_text(item)?);
            }
            (Param::NumericArray(vals), "numeric")
        }
        SqlType::Boolean | SqlType::Jsonb => return Err(invalid("invalid operator")),
    };
    let ph = binder.push(param);
    Ok(format!("{quoted} = ANY({ph}::{cast}[])"))
}

fn compile_filter(
    view: &ViewMeta,
    filter: &Filter,
    binder: &mut Binder,
) -> Result<String, ApiError> {
    let col = column(view, &filter.column)?;
    if !filter_ops(col.sql_type).contains(&filter.op) {
        return Err(ApiError::new(
            ErrorCode::OperatorNotAllowed,
            format!(
                "operator {} does not apply to {}",
                filter.op.as_str(),
                col.sql_type.as_str()
            ),
        ));
    }
    let quoted = q_col(col);
    if !filter.op.needs_value() {
        if filter.value.as_ref().is_some_and(|value| !value.is_null()) {
            return Err(invalid(format!(
                "operator {} takes no value",
                filter.op.as_str()
            )));
        }
        return Ok(null_sql(col.sql_type, filter.op, &quoted));
    }
    let Some(value) = filter.value.as_ref().filter(|value| !value.is_null()) else {
        return Err(invalid("the value is missing"));
    };
    match filter.op {
        FilterOp::In => in_sql(col, &quoted, value, binder),
        FilterOp::Contains => like_sql(&quoted, value, true, binder),
        FilterOp::StartsWith => like_sql(&quoted, value, false, binder),
        FilterOp::Eq
        | FilterOp::Neq
        | FilterOp::Gt
        | FilterOp::Gte
        | FilterOp::Lt
        | FilterOp::Lte => cmp_sql(col, filter.op, &quoted, value, binder),
        FilterOp::IsNull | FilterOp::NotNull | FilterOp::IsTrue | FilterOp::IsFalse => {
            Err(invalid("invalid operator"))
        }
    }
}

/// `jsonb 'null'` counts as empty: the cell does not distinguish JSON null from SQL NULL.
fn null_sql(sql_type: SqlType, op: FilterOp, quoted: &str) -> String {
    match (sql_type, op) {
        (SqlType::Jsonb, FilterOp::IsNull) => {
            format!("({quoted} IS NULL OR {quoted} = 'null'::jsonb)")
        }
        (SqlType::Jsonb, FilterOp::NotNull) => {
            format!("({quoted} IS NOT NULL AND {quoted} IS DISTINCT FROM 'null'::jsonb)")
        }
        (_, FilterOp::IsNull) => format!("{quoted} IS NULL"),
        (_, FilterOp::NotNull) => format!("{quoted} IS NOT NULL"),
        (_, FilterOp::IsTrue) => format!("{quoted} IS TRUE"),
        (_, FilterOp::IsFalse) => format!("{quoted} IS FALSE"),
        _ => unreachable!("operator without a value"),
    }
}

fn too_many_filters() -> ApiError {
    ApiError::new(ErrorCode::TooManyFilters, "there are more than 10 filters")
}

/// The `_documents` pseudo-table: the view holds every table and there is no `"table" = $n`.
///
/// An id is not unique across tables, so [`id_index_page`] does not use `vitral_browser_keys`
/// for this name. The scan, the count, and the row do read that view, and they exclude the
/// `_auth` area (prefix and physical names). If [`id_keyset_sql`] is given the name
/// `_documents`, it does the same.
fn spans_all_tables(view: &ViewMeta) -> bool {
    view.view == sqlread::ALL_VIEW && view.implicit_table.is_none()
}

/// `column_sql` is already quoted (`"table"`, `v."table"`, or `k.table_name`).
/// Source of truth: [`sqlread::exclude_hidden_sql`].
fn exclude_hidden_sql(column_sql: &str) -> String {
    sqlread::exclude_hidden_sql(column_sql)
}

/// `plan_views` annotates `{table}: …` or `{table}.{field}: …`. A hidden table is not added to `skipped`.
fn omit_hidden_skipped(skipped: Vec<String>) -> Vec<String> {
    skipped
        .into_iter()
        .filter(|note| !skip_note_hidden(note))
        .collect()
}

fn skip_note_hidden(note: &str) -> bool {
    let head = note.split_once(": ").map(|(head, _)| head).unwrap_or(note);
    // `{table}.{field}`: the table only. `deals._authfoo` and `notes.auth_sessions` stay.
    let table = head.split_once('.').map(|(table, _)| table).unwrap_or(head);
    crate::databrowse_write::is_hidden_table(table)
}

fn ensure_filter_count(filters: &[Filter]) -> Result<(), ApiError> {
    if filters.len() > MAX_FILTERS {
        Err(too_many_filters())
    } else {
        Ok(())
    }
}

fn push_filters(
    view: &ViewMeta,
    filters: &[Filter],
    tenant_id: Option<&str>,
    binder: &mut Binder,
) -> Result<Vec<String>, ApiError> {
    ensure_filter_count(filters)?;
    let mut preds = Vec::new();
    if let Some(table) = &view.implicit_table {
        let col = column(view, "table")?;
        let ph = binder.push(Param::Text(table.clone()));
        preds.push(format!("{} = {ph}", q_col(col)));
    }
    if spans_all_tables(view) {
        let col = column(view, "table")?;
        preds.push(exclude_hidden_sql(&q_col(col)));
    }
    if let Some(tenant) = tenant_id {
        if tenant.len() > MAX_VALUE_BYTES {
            return Err(value_too_long("the value exceeds 1024 bytes"));
        }
        let col = column(view, "tenantId")?;
        let ph = binder.push(Param::Text(tenant.to_string()));
        preds.push(format!("{} = {ph}", q_col(col)));
    }
    for filter in filters {
        preds.push(compile_filter(view, filter, binder)?);
    }
    Ok(preds)
}

fn project_expr(col: &ColumnInfo) -> Vec<String> {
    let q = format!("page.{}", q_col(col));
    let alias = q_col(col);
    match col.sql_type {
        // The decimal travels as text: this repo does not enable sqlx's decimal feature.
        SqlType::Numeric => vec![format!("{q}::text AS {alias}")],
        SqlType::Boolean => vec![format!("{q} AS {alias}")],
        SqlType::Text if col.name == "id" => vec![format!("{q} AS {alias}")],
        SqlType::Text => {
            let preview = quote_ident(&format!("{}__preview", col.name));
            let bytes = quote_ident(&format!("{}__bytes", col.name));
            vec![
                format!(
                    "CASE WHEN octet_length({q}) > {TRUNCATION_BYTES} THEN NULL ELSE {q} END AS {alias}"
                ),
                format!(
                    "CASE WHEN octet_length({q}) > {TRUNCATION_BYTES} THEN left({q}, {TRUNCATION_BYTES}) END AS {preview}"
                ),
                format!("octet_length({q}) AS {bytes}"),
            ]
        }
        // `octet_length(c::text)`, not `pg_column_size`: that measures already-compressed jsonb
        // and would let a large document through (especially `_doc`).
        SqlType::Jsonb => {
            let preview = quote_ident(&format!("{}__preview", col.name));
            let bytes = quote_ident(&format!("{}__bytes", col.name));
            let len = format!("octet_length({q}::text)");
            vec![
                format!("CASE WHEN {len} > {TRUNCATION_BYTES} THEN NULL ELSE {q} END AS {alias}"),
                format!(
                    "CASE WHEN {len} > {TRUNCATION_BYTES} THEN left({q}::text, {TRUNCATION_BYTES}) ELSE NULL END AS {preview}"
                ),
                format!("{len} AS {bytes}"),
            ]
        }
    }
}

/// Sort value at the end of the `SELECT`. Text is cut to 8193 bytes plus its real length.
/// Numeric and boolean are left alone, except for the `::text` on numeric so it can be read.
fn sort_tail(sort: &ColumnInfo) -> Vec<String> {
    let q = format!("page.{}", q_col(sort));
    match sort.sql_type {
        SqlType::Text => vec![
            format!("left({q}, {SORT_PROBE_BYTES}) AS \"__sort\""),
            format!("octet_length({q}) AS \"__sort_bytes\""),
        ],
        SqlType::Numeric => vec![format!("{q}::text AS \"__sort\"")],
        SqlType::Boolean => vec![format!("{q} AS \"__sort\"")],
        SqlType::Jsonb => unreachable!("jsonb is not sortable"),
    }
}

fn order_sql(sort: &ColumnInfo, dir: Dir, id_col: &ColumnInfo) -> String {
    let word = match dir {
        Dir::Asc => "ASC",
        Dir::Desc => "DESC",
    };
    if sort.name == "id" {
        format!("ORDER BY {} {word}", q_col(sort))
    } else {
        // NULLS LAST on asc and NULLS FIRST on desc: the keyset predicate stays monotonic.
        let nulls = match dir {
            Dir::Asc => "NULLS LAST",
            Dir::Desc => "NULLS FIRST",
        };
        format!(
            "ORDER BY {} {word} {nulls}, {} {word}",
            q_col(sort),
            q_col(id_col)
        )
    }
}

fn cursor_param(sort: &ColumnInfo, key: &Option<CursorKey>) -> Result<Option<Param>, ApiError> {
    match (sort.name.as_str(), sort.sql_type, key) {
        ("id", _, None) => Err(cursor_invalid()),
        (_, _, None) => Ok(None),
        (_, SqlType::Text, Some(CursorKey::Text(text))) => Ok(Some(Param::Text(text.clone()))),
        (_, SqlType::Numeric, Some(CursorKey::Text(text)))
            if text.len() <= MAX_VALUE_BYTES && is_numeric_literal(text) =>
        {
            Ok(Some(Param::Numeric(text.clone())))
        }
        (_, SqlType::Boolean, Some(CursorKey::Bool(value))) => Ok(Some(Param::Bool(*value))),
        _ => Err(cursor_invalid()),
    }
}

/// Keyset with NULLS LAST (asc) or NULLS FIRST (desc). `id` breaks ties in the same direction.
/// With a non-null `v` and asc: `(c > $v OR (c = $v AND id > $id) OR c IS NULL)`.
/// With a null `v` and asc: `(c IS NULL AND id > $id)`. Desc mirrors the operators.
fn keyset(
    sort: &ColumnInfo,
    dir: Dir,
    id_col: &ColumnInfo,
    cursor: &Cursor,
    binder: &mut Binder,
) -> Result<String, ApiError> {
    let id_sql = q_col(id_col);
    let id_op = match dir {
        Dir::Asc => ">",
        Dir::Desc => "<",
    };
    if sort.name == "id" {
        // `id` is not NULL. `k` must be that same id; otherwise the cursor is not for this row.
        id_key_matches(sort, &cursor.key, &cursor.id)?;
        let ph = binder.push(Param::Text(cursor.id.clone()));
        return Ok(format!("{id_sql} {id_op} {ph}"));
    }
    let col = q_col(sort);
    let cast = match sort.sql_type {
        SqlType::Numeric => "::numeric",
        _ => "",
    };
    match cursor_param(sort, &cursor.key)? {
        None => {
            let id_ph = binder.push(Param::Text(cursor.id.clone()));
            if dir == Dir::Asc {
                Ok(format!("({col} IS NULL AND {id_sql} {id_op} {id_ph})"))
            } else {
                Ok(format!(
                    "(({col} IS NULL AND {id_sql} {id_op} {id_ph}) OR {col} IS NOT NULL)"
                ))
            }
        }
        Some(param) => {
            // The same `$n` is used in the `>` and in the `=`.
            let ph = binder.push(param);
            let id_ph = binder.push(Param::Text(cursor.id.clone()));
            let cmp = format!("{col} {id_op} {ph}{cast}");
            let eq = format!("{col} = {ph}{cast}");
            if dir == Dir::Asc {
                Ok(format!(
                    "({cmp} OR ({eq} AND {id_sql} {id_op} {id_ph}) OR {col} IS NULL)"
                ))
            } else {
                Ok(format!("({cmp} OR ({eq} AND {id_sql} {id_op} {id_ph}))"))
            }
        }
    }
}

fn relation(view: &ViewMeta) -> String {
    format!("{}.{}", quote_ident(&view.schema), quote_ident(&view.view))
}

fn where_sql(preds: &[String]) -> String {
    if preds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", preds.join(" AND "))
    }
}

/// Builds the `SELECT` for a page. `cursor` is already decoded; if it does not match the request,
/// the error is `cursor_mismatch`.
pub fn build_rows_query(
    view: &ViewMeta,
    req: &RowsRequest,
    cursor: Option<&Cursor>,
) -> Result<BuiltQuery, ApiError> {
    validate_limit(req.limit)?;
    // The filter cap wins over an invalid column or sort.
    ensure_filter_count(&req.filters)?;
    let sort = resolve_sort(view, req)?;
    let projected = resolve_projection(view, req)?;
    let id_col = column(view, "id")?;
    let mut binder = Binder::new();
    let mut preds = push_filters(view, &req.filters, req.tenant_id.as_deref(), &mut binder)?;
    if let Some(cursor) = cursor {
        if cursor.table != view.table
            || cursor.sort_column != sort.col.name
            || cursor.dir != sort.dir
            || cursor.filters_hash != filters_hash(&req.filters, req.tenant_id.as_deref())
        {
            return Err(cursor_mismatch());
        }
        preds.push(keyset(sort.col, sort.dir, id_col, cursor, &mut binder)?);
    }
    let mut inner = projected.clone();
    if sort.col.name != "id" && !inner.iter().any(|col| col.name == sort.col.name) {
        inner.push(sort.col);
    }
    if !inner.iter().any(|col| col.name == "id") {
        inner.push(id_col);
    }
    let mut outer = Vec::new();
    for col in &projected {
        outer.extend(project_expr(col));
    }
    let raw_sort = sort.col.name != "id"
        && (sort.col.sql_type == SqlType::Text
            || !projected.iter().any(|col| col.name == sort.col.name));
    let raw_id = !projected.iter().any(|col| col.name == "id");
    if raw_sort {
        outer.extend(sort_tail(sort.col));
    }
    if raw_id {
        outer.push(format!("page.{} AS \"__id\"", q_col(id_col)));
    }
    // Fixed list (51, 101, 251, 501). A literal, not `$n`: without sqlx's decimal feature
    // the parameter would be sent as text and `LIMIT` would reject it.
    let fetch = u32::from(req.limit) + 1;
    let inner_sql = inner
        .iter()
        .map(|col| q_col(col))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "WITH page AS (SELECT {inner_sql} FROM {}{} {} LIMIT {fetch}) SELECT {} FROM page",
        relation(view),
        where_sql(&preds),
        order_sql(sort.col, sort.dir, id_col),
        outer.join(", "),
    );
    Ok(BuiltQuery {
        sql,
        params: binder.params,
        columns: projected.iter().map(|col| col.name.clone()).collect(),
        raw_sort,
        raw_id,
    })
}

pub fn build_count_query(view: &ViewMeta, req: &CountRequest) -> Result<CountPlan, ApiError> {
    let mut binder = Binder::new();
    let preds = push_filters(view, &req.filters, req.tenant_id.as_deref(), &mut binder)?;
    match req.mode {
        CountMode::Estimate => {
            if catalog_estimate_applies(req) {
                Ok(CountPlan::Estimate)
            } else {
                Ok(CountPlan::NoEstimate)
            }
        }
        CountMode::Exact => {
            let sql = format!(
                "SELECT count(*) FROM (SELECT 1 FROM {}{} LIMIT {EXACT_COUNT_SCAN_LIMIT}) AS s",
                relation(view),
                where_sql(&preds),
            );
            Ok(CountPlan::Exact(BuiltQuery {
                sql,
                params: binder.params,
                columns: Vec::new(),
                raw_sort: false,
                raw_id: false,
            }))
        }
    }
}

/// The catalog estimate cannot filter. `tenantId` counts as a filter:
/// with it there is no number either, just as if it had come in `filters`.
pub fn catalog_estimate_applies(req: &CountRequest) -> bool {
    req.filters.is_empty() && req.tenant_id.is_none()
}

/// Sorting by `id`: the cursor `k` is that id. Any other value is `cursor_invalid`.
fn id_key_matches(sort: &ColumnInfo, key: &Option<CursorKey>, id: &str) -> Result<(), ApiError> {
    if sort.name != "id" {
        return Ok(());
    }
    match key {
        Some(CursorKey::Text(text)) if text == id => Ok(()),
        _ => Err(cursor_invalid()),
    }
}

/// Cursor `k`. A number travels as a decimal string, never as a JSON number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorKey {
    Text(String),
    Bool(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub table: String,
    pub sort_column: String,
    pub dir: Dir,
    pub filters_hash: String,
    pub key: Option<CursorKey>,
    pub id: String,
}

/// Canonical JSON of `{filters, tenantId}`: sorted keys, no spaces.
fn canonical_scope(filters: &[Filter], tenant_id: Option<&str>) -> String {
    let filters_json = filters
        .iter()
        .map(|filter| {
            let mut item = Map::new();
            item.insert("column".into(), Value::String(filter.column.clone()));
            item.insert("op".into(), Value::String(filter.op.as_str().to_string()));
            item.insert("value".into(), filter.value.clone().unwrap_or(Value::Null));
            Value::Object(item)
        })
        .collect();
    let mut root = Map::new();
    root.insert("filters".into(), Value::Array(filters_json));
    root.insert(
        "tenantId".into(),
        match tenant_id {
            Some(tenant) => Value::String(tenant.to_string()),
            None => Value::Null,
        },
    );
    serde_json::to_string(&Value::Object(root)).expect("the cursor scope is JSON")
}

fn hex_prefix(bytes: &[u8], n: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(n * 2);
    for byte in bytes.iter().take(n) {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

/// First 16 hex characters of the SHA-256 of the scope. This is not a signature: the cursor grants no authority.
pub fn filters_hash(filters: &[Filter], tenant_id: Option<&str>) -> String {
    let digest = Sha256::digest(canonical_scope(filters, tenant_id).as_bytes());
    hex_prefix(&digest, 8)
}

#[derive(Serialize)]
struct CursorOut<'a> {
    v: u64,
    t: &'a str,
    s: [&'a str; 2],
    f: &'a str,
    k: &'a Value,
    id: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorWire {
    v: u64,
    t: String,
    s: (String, String),
    f: String,
    k: Value,
    id: String,
}

pub fn encode_cursor(cursor: &Cursor) -> Result<String, ApiError> {
    let key = match &cursor.key {
        None => Value::Null,
        Some(CursorKey::Text(text)) => Value::String(text.clone()),
        Some(CursorKey::Bool(value)) => Value::Bool(*value),
    };
    let bytes = serde_json::to_vec(&CursorOut {
        v: CURSOR_VERSION,
        t: &cursor.table,
        s: [&cursor.sort_column, cursor.dir.as_str()],
        f: &cursor.filters_hash,
        k: &key,
        id: &cursor.id,
    })
    .map_err(|_| cursor_invalid())?;
    let raw = URL_SAFE_NO_PAD.encode(bytes);
    if raw.len() > MAX_CURSOR_BYTES {
        return Err(cursor_invalid());
    }
    Ok(raw)
}

fn retype_key(sort: &ColumnInfo, key: &Value) -> Result<Option<CursorKey>, ApiError> {
    let parsed = if key.is_null() {
        None
    } else {
        match sort.sql_type {
            SqlType::Text => match key {
                Value::String(text) => Some(CursorKey::Text(text.clone())),
                _ => return Err(cursor_invalid()),
            },
            SqlType::Numeric => match key {
                Value::String(text)
                    if text.len() <= MAX_VALUE_BYTES && is_numeric_literal(text) =>
                {
                    Some(CursorKey::Text(text.clone()))
                }
                _ => return Err(cursor_invalid()),
            },
            SqlType::Boolean => match key {
                Value::Bool(value) => Some(CursorKey::Bool(*value)),
                _ => return Err(cursor_invalid()),
            },
            SqlType::Jsonb => return Err(cursor_invalid()),
        }
    };
    if sort.name == "id" && parsed.is_none() {
        return Err(cursor_invalid());
    }
    Ok(parsed)
}

pub fn decode_cursor(raw: &str, view: &ViewMeta, req: &RowsRequest) -> Result<Cursor, ApiError> {
    if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES {
        return Err(cursor_invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| cursor_invalid())?;
    let wire: CursorWire = serde_json::from_slice(&bytes).map_err(|_| cursor_invalid())?;
    if wire.v != CURSOR_VERSION {
        return Err(cursor_invalid());
    }
    if wire.f.len() != 16
        || !wire
            .f
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(cursor_invalid());
    }
    let dir = match wire.s.1.as_str() {
        "asc" => Dir::Asc,
        "desc" => Dir::Desc,
        _ => return Err(cursor_invalid()),
    };
    validate_limit(req.limit)?;
    ensure_filter_count(&req.filters)?;
    let sort = resolve_sort(view, req)?;
    let mut scratch = Binder::new();
    push_filters(view, &req.filters, req.tenant_id.as_deref(), &mut scratch)?;
    if wire.t != view.table
        || wire.s.0 != sort.col.name
        || dir != sort.dir
        || wire.f != filters_hash(&req.filters, req.tenant_id.as_deref())
    {
        return Err(cursor_mismatch());
    }
    let key = retype_key(sort.col, &wire.k)?;
    id_key_matches(sort.col, &key, &wire.id)?;
    Ok(Cursor {
        table: wire.t,
        sort_column: wire.s.0,
        dir,
        filters_hash: wire.f,
        key,
        id: wire.id,
    })
}

/// Builds the `nextCursor` of the row that would open the next page.
///
/// If the sort value exceeds [`MAX_SORT_VALUE_BYTES`], the error is
/// [`ErrorCode::SortValueTooLong`] (422). It is not `cursor_invalid`: that code
/// is for a cursor the client sent. Text that fits in 8192 bytes
/// but not in the already-encoded cap (JSON escapes) is also `sort_value_too_long`.
pub fn next_cursor(
    view: &ViewMeta,
    req: &RowsRequest,
    key: Option<CursorKey>,
    id: &str,
) -> Result<String, ApiError> {
    validate_limit(req.limit)?;
    ensure_filter_count(&req.filters)?;
    let sort = resolve_sort(view, req)?;
    let mut scratch = Binder::new();
    push_filters(view, &req.filters, req.tenant_id.as_deref(), &mut scratch)?;
    id_key_matches(sort.col, &key, id)?;
    if let Some(CursorKey::Text(text)) = &key
        && text.len() > MAX_SORT_VALUE_BYTES
    {
        return Err(sort_value_too_long());
    }
    let cursor = Cursor {
        table: view.table.clone(),
        sort_column: sort.col.name.clone(),
        dir: sort.dir,
        filters_hash: filters_hash(&req.filters, req.tenant_id.as_deref()),
        key,
        id: id.to_string(),
    };
    encode_cursor(&cursor).map_err(|_| sort_value_too_long())
}

/// Decodes `req.cursor` if present and builds the query.
pub fn rows_query(view: &ViewMeta, req: &RowsRequest) -> Result<BuiltQuery, ApiError> {
    let cursor = match &req.cursor {
        Some(raw) => Some(decode_cursor(raw, view, req)?),
        None => None,
    };
    build_rows_query(view, req, cursor.as_ref())
}

/// Sort by `id` with no other filters: the page comes from [`sqlread::BROWSER_KEYS_VIEW`]
/// (the `documents` index) and the cells come from the `security_barrier` view.
///
/// A `JOIN LATERAL` does not work: the lateral predicate is not pushed into a
/// `security_barrier` view (Postgres gives up in `qual_is_pushdown_safe`). Two queries in the
/// same transaction see the same snapshot. `_documents` is excluded: the id is repeated across
/// tables. That page is built by the scan, with the hidden-prefix predicate.
pub fn id_index_page(view: &ViewMeta, req: &RowsRequest) -> Result<bool, ApiError> {
    validate_limit(req.limit)?;
    ensure_filter_count(&req.filters)?;
    let sort = resolve_sort(view, req)?;
    let one_table = view.declared || view.implicit_table.is_some();
    Ok(one_table && req.filters.is_empty() && sort.col.name == "id")
}

/// `SELECT` for the id page. The handler runs it as-is; so does the `EXPLAIN` test.
///
/// It does not name `documents`. `tenant_id` is included only if `tenantId` was given: an `OR` with NULL
/// does not use the index. If `table_name` is `_documents`, there is no equality on that name
/// (it would return no rows): the predicate is the hidden prefix on `k.table_name`.
pub fn id_keyset_sql(
    engine_schema: &str,
    table_name: &str,
    tenant_id: Option<&str>,
    after_id: Option<&str>,
    dir: Dir,
    limit: u16,
) -> Result<BuiltQuery, ApiError> {
    validate_limit(limit)?;
    if has_nul(table_name) || tenant_id.is_some_and(has_nul) || after_id.is_some_and(has_nul) {
        return Err(invalid("the text contains a null byte"));
    }
    if let Some(tenant) = tenant_id
        && tenant.len() > MAX_VALUE_BYTES
    {
        return Err(value_too_long("the value exceeds 1024 bytes"));
    }
    let mut binder = Binder::new();
    let mut preds = if table_name == sqlread::ALL_VIEW {
        vec![exclude_hidden_sql("k.table_name")]
    } else {
        vec![format!(
            "k.table_name = {}",
            binder.push(Param::Text(table_name.to_string()))
        )]
    };
    if let Some(tenant) = tenant_id {
        preds.push(format!(
            "k.tenant_id = {}",
            binder.push(Param::Text(tenant.to_string()))
        ));
    }
    if let Some(id) = after_id {
        let op = match dir {
            Dir::Asc => ">",
            Dir::Desc => "<",
        };
        preds.push(format!("k.id {op} {}", binder.push(Param::Text(id.to_string()))));
    }
    let word = match dir {
        Dir::Asc => "ASC",
        Dir::Desc => "DESC",
    };
    let fetch = u32::from(limit) + 1;
    let sql = format!(
        "SELECT k.id FROM {}.{} k WHERE {} ORDER BY k.id {word} LIMIT {fetch}",
        quote_ident(engine_schema),
        quote_ident(sqlread::BROWSER_KEYS_VIEW),
        preds.join(" AND "),
    );
    Ok(BuiltQuery {
        sql,
        params: binder.params,
        columns: vec!["id".into()],
        raw_sort: false,
        raw_id: false,
    })
}

fn has_nul(text: &str) -> bool {
    text.as_bytes().contains(&0)
}

fn value_has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => has_nul(text),
        Value::Array(items) => items.iter().any(value_has_nul),
        Value::Object(map) => map.iter().any(|(key, item)| has_nul(key) || value_has_nul(item)),
        _ => false,
    }
}

fn reject_nul_rows(req: &RowsRequest) -> Result<(), ApiError> {
    if req.tenant_id.as_deref().is_some_and(has_nul) || req.cursor.as_deref().is_some_and(has_nul) {
        return Err(invalid("the text contains a null byte"));
    }
    if let Some(sort) = &req.sort
        && has_nul(&sort.column)
    {
        return Err(invalid("the text contains a null byte"));
    }
    if let Some(columns) = &req.columns
        && columns.iter().any(|name| has_nul(name))
    {
        return Err(invalid("the text contains a null byte"));
    }
    for filter in &req.filters {
        if has_nul(&filter.column) || filter.value.as_ref().is_some_and(value_has_nul) {
            return Err(invalid("the text contains a null byte"));
        }
    }
    Ok(())
}

fn reject_nul_count(req: &CountRequest) -> Result<(), ApiError> {
    if req.tenant_id.as_deref().is_some_and(has_nul) {
        return Err(invalid("the text contains a null byte"));
    }
    for filter in &req.filters {
        if has_nul(&filter.column) || filter.value.as_ref().is_some_and(value_has_nul) {
            return Err(invalid("the text contains a null byte"));
        }
    }
    Ok(())
}

/// Cells for the ids already chosen. Same outer `SELECT` as [`build_rows_query`], with no order:
/// the id list supplies the order. The handler runs it as-is; so does the `EXPLAIN` test.
pub fn build_ids_fetch(view: &ViewMeta, req: &RowsRequest, ids: &[String]) -> Result<BuiltQuery, ApiError> {
    let projected = resolve_projection(view, req)?;
    let id_col = column(view, "id")?;
    let mut binder = Binder::new();
    let mut preds = Vec::new();
    if let Some(table) = &view.implicit_table {
        let col = column(view, "table")?;
        let ph = binder.push(Param::Text(table.clone()));
        preds.push(format!("{} = {ph}", q_col(col)));
    }
    if spans_all_tables(view) {
        let col = column(view, "table")?;
        preds.push(exclude_hidden_sql(&q_col(col)));
    }
    let ph = binder.push(Param::TextArray(ids.to_vec()));
    preds.push(format!("{} = ANY({ph})", q_col(id_col)));
    let mut inner = projected.clone();
    if !inner.iter().any(|col| col.name == "id") {
        inner.push(id_col);
    }
    let mut outer = Vec::new();
    for col in &projected {
        outer.extend(project_expr(col));
    }
    let raw_id = !projected.iter().any(|col| col.name == "id");
    if raw_id {
        outer.push(format!("page.{} AS \"__id\"", q_col(id_col)));
    }
    let inner_sql = inner.iter().map(|col| q_col(col)).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "WITH page AS (SELECT {inner_sql} FROM {}{}) SELECT {} FROM page",
        relation(view),
        where_sql(&preds),
        outer.join(", "),
    );
    Ok(BuiltQuery {
        sql,
        params: binder.params,
        columns: projected.iter().map(|col| col.name.clone()).collect(),
        raw_sort: false,
        raw_id,
    })
}

fn row_sql(view: &ViewMeta, engine_schema: &str, id: &str) -> Result<BuiltQuery, ApiError> {
    if has_nul(id) {
        return Err(invalid("the text contains a null byte"));
    }
    let id_col = column(view, "id")?;
    let tenant_col = column(view, "tenantId")?;
    let doc_col = column(view, "_doc")?;
    let mut binder = Binder::new();
    let mut preds = Vec::new();
    let id_sql = format!("v.{}", q_col(id_col));
    // The same `$n` in the view predicate and in `k.table_name`: one value, one snapshot.
    let table_match = if let Some(table) = &view.implicit_table {
        let col = column(view, "table")?;
        let ph = binder.push(Param::Text(table.clone()));
        preds.push(format!("v.{} = {ph}", q_col(col)));
        format!("k.table_name = {ph}")
    } else if view.declared {
        let ph = binder.push(Param::Text(view.table.clone()));
        format!("k.table_name = {ph}")
    } else {
        let col = column(view, "table")?;
        format!("k.table_name = v.{}", q_col(col))
    };
    if spans_all_tables(view) {
        let col = column(view, "table")?;
        preds.push(exclude_hidden_sql(&format!("v.{}", q_col(col))));
        preds.push(exclude_hidden_sql("k.table_name"));
    }
    let id_ph = binder.push(Param::Text(id.to_string()));
    preds.push(format!("{id_sql} = {id_ph}"));
    let doc = format!("v.{}", q_col(doc_col));
    let keys = format!(
        "{}.{}",
        quote_ident(engine_schema),
        quote_ident(sqlread::BROWSER_KEYS_VIEW),
    );
    // The large document is not sent: if it exceeds 4 MiB the column comes back NULL and the length still does.
    // `version` comes from the keys view in this same statement, not in another.
    let sql = format!(
        "SELECT {id_sql}, v.{tenant}, octet_length({doc}::text), \
         CASE WHEN octet_length({doc}::text) > {ROW_MAX_BYTES} THEN NULL ELSE {doc} END, \
         k.version FROM {rel} AS v JOIN {keys} AS k ON k.id = {id_sql} AND {table_match}{where_clause} LIMIT 2",
        tenant = q_col(tenant_col),
        rel = relation(view),
        where_clause = where_sql(&preds),
    );
    Ok(BuiltQuery {
        sql,
        params: binder.params,
        columns: Vec::new(),
        raw_sort: false,
        raw_id: false,
    })
}

/// Cap on the full row (`dataRow`).
pub const ROW_MAX_BYTES: i64 = 4 * 1024 * 1024;
/// At most this many table names from the index scan.
const CATALOG_NAME_CAP: i64 = 1000;

/// A route error. `Internal` is 500 and does not include the cause.
#[derive(Debug)]
pub enum BrowseFail {
    Api(ApiError),
    Internal,
}

impl From<ApiError> for BrowseFail {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

fn is_timeout(err: &BrowseFail) -> bool {
    matches!(err, BrowseFail::Api(err) if err.code() == ErrorCode::QueryTimeout)
}

fn count_timed_out() -> CountResponse {
    CountResponse {
        value: None,
        exact: false,
        capped: false,
    }
}

fn internal_fail(err: impl std::fmt::Display) -> BrowseFail {
    eprintln!("data browser: {err}");
    BrowseFail::Internal
}

fn sql_fail(err: sqlx::Error) -> BrowseFail {
    if let Some(db) = err.as_database_error() {
        match db.code().as_deref() {
            // 57014 statement_timeout, 55P03 lock_timeout. Both are the query cap.
            Some("57014" | "55P03") => {
                return BrowseFail::Api(ApiError::new(
                    ErrorCode::QueryTimeout,
                    "the query took too long",
                ));
            }
            Some("22021") => {
                return BrowseFail::Api(invalid("the text contains a null byte"));
            }
            _ => {}
        }
    }
    internal_fail(err)
}

struct TableStats {
    reltuples: f64,
    n_distinct: Option<f64>,
    mcv: Vec<(String, f64)>,
}

fn round_rows(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else {
        value.round() as u64
    }
}

/// Estimated rows of a table, from `pg_stats` of `documents.table_name`.
/// A negative `reltuples` (no `ANALYZE` yet) does not estimate.
fn estimate_rows(name: &str, stats: &TableStats) -> Option<u64> {
    if stats.reltuples < 0.0 {
        return None;
    }
    if let Some((_, freq)) = stats.mcv.iter().find(|(value, _)| value == name) {
        return Some(round_rows(*freq * stats.reltuples));
    }
    let n_distinct = stats.n_distinct?;
    let distinct = if n_distinct > 0.0 {
        n_distinct
    } else if n_distinct < 0.0 {
        -n_distinct * stats.reltuples
    } else {
        return None;
    };
    let sum_freq: f64 = stats.mcv.iter().map(|(_, freq)| *freq).sum();
    let others = distinct - stats.mcv.len() as f64;
    if others <= 0.0 {
        return Some(0);
    }
    let remaining = (1.0 - sum_freq).max(0.0);
    Some(round_rows((remaining / others) * stats.reltuples))
}

fn estimate_all(stats: &TableStats) -> Option<u64> {
    if stats.reltuples < 0.0 {
        None
    } else {
        Some(round_rows(stats.reltuples))
    }
}

const MAX_BODY_BYTES: usize = 64 * 1024;
const BUSY_WAIT: Duration = Duration::from_secs(2);
const ROWS_TIMEOUT_MS: u64 = 5_000;
const COUNT_TIMEOUT_MS: u64 = 3_000;
const ROW_TIMEOUT_MS: u64 = 2_000;

/// Debug-only overrides for the tests: a release binary ignores them (CI runs `cargo test` without
/// `--release`, so `debug_assertions` stays on; see .github/workflows/ci.yml).
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TestHooks {
    /// `VITRAL_DATA_BROWSER_STATEMENT_MS`: `statement_timeout` of the reads, 1 to 60 000.
    pub statement_ms: Option<u64>,
    /// `VITRAL_DATA_BROWSER_TEST_SLEEP_MS`: `SELECT pg_sleep` after `SET ROLE`, in the same
    /// transaction, to map SQLSTATE 57014 without depending on a query that cannot be bounded.
    pub sleep_ms: Option<u64>,
    /// `VITRAL_DATA_BROWSER_TEST_INSERT_ID`: the id of every inserted document.
    pub insert_id: Option<String>,
}

impl TestHooks {
    /// The hooks with the variables coming from `get`. A value that is not valid counts as not set.
    #[cfg(debug_assertions)]
    fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let ms = |name: &str| get(name).and_then(|value| value.parse::<u64>().ok());
        Self {
            statement_ms: ms("VITRAL_DATA_BROWSER_STATEMENT_MS"),
            sleep_ms: ms("VITRAL_DATA_BROWSER_TEST_SLEEP_MS"),
            insert_id: get("VITRAL_DATA_BROWSER_TEST_INSERT_ID"),
        }
    }

    fn statement_ms(&self, default_ms: u64) -> u64 {
        if !cfg!(debug_assertions) {
            return default_ms;
        }
        self.statement_ms
            .filter(|ms| (1..=60_000).contains(ms))
            .unwrap_or(default_ms)
    }

    fn sleep_secs(&self) -> Option<f64> {
        if !cfg!(debug_assertions) {
            return None;
        }
        self.sleep_ms
            .filter(|ms| *ms > 0)
            .map(|ms| ms as f64 / 1000.0)
    }

    fn insert_id(&self) -> Option<&str> {
        if !cfg!(debug_assertions) {
            return None;
        }
        self.insert_id
            .as_deref()
            .filter(|id| !id.is_empty() && !has_nul(id))
    }
}

/// What the routes of one engine share: the read and write semaphores, sized at startup, and the
/// test hooks. A process runs one engine; tests run several, and none waits behind another.
pub struct DataBrowser {
    reads: Arc<Semaphore>,
    writes: Arc<Semaphore>,
    hooks: Mutex<TestHooks>,
}

impl DataBrowser {
    /// `VITRAL_DATA_BROWSER_CONCURRENCY` (2) and `VITRAL_DATA_BROWSER_WRITE_CONCURRENCY` (1), 1 to 64.
    pub(crate) fn from_env() -> Self {
        let sized = |name: &str, default: usize| {
            Arc::new(Semaphore::new(
                crate::limits::env_usize(name, default).clamp(1, 64),
            ))
        };
        #[cfg(debug_assertions)]
        let hooks = TestHooks::from_lookup(&|name| std::env::var(name).ok());
        #[cfg(not(debug_assertions))]
        let hooks = TestHooks::default();
        Self {
            reads: sized("VITRAL_DATA_BROWSER_CONCURRENCY", 2),
            writes: sized("VITRAL_DATA_BROWSER_WRITE_CONCURRENCY", 1),
            hooks: Mutex::new(hooks),
        }
    }

    fn hooks(&self) -> TestHooks {
        self.hooks
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub(crate) fn set_hooks(&self, hooks: TestHooks) {
        *self.hooks.lock().unwrap_or_else(|err| err.into_inner()) = hooks;
    }
}

/// Holds a read permit of this engine. Used by the 429 test: with
/// `VITRAL_DATA_BROWSER_CONCURRENCY=1`, the next request waits 2 s and responds `busy`.
#[doc(hidden)]
pub async fn test_hold_permit(engine: &Engine) -> OwnedSemaphorePermit {
    hold(&engine.data_browser().reads).await
}

/// Holds a write permit of this engine. With the default (1), the next request
/// waits 2 s and responds `busy`.
#[doc(hidden)]
pub async fn test_hold_write_permit(engine: &Engine) -> OwnedSemaphorePermit {
    hold(&engine.data_browser().writes).await
}

async fn hold(semaphore: &Arc<Semaphore>) -> OwnedSemaphorePermit {
    semaphore
        .clone()
        .acquire_owned()
        .await
        .expect("the data browser semaphore is closed")
}

async fn acquire_permit(engine: &Engine) -> Result<OwnedSemaphorePermit, ApiError> {
    acquire(&engine.data_browser().reads).await
}

async fn acquire_write_permit(engine: &Engine) -> Result<OwnedSemaphorePermit, ApiError> {
    acquire(&engine.data_browser().writes).await
}

async fn acquire(semaphore: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    match tokio::time::timeout(BUSY_WAIT, semaphore.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(ApiError::new(ErrorCode::Busy, "the server is busy").retry_after(1)),
    }
}

fn browser_cache() -> &'static tokio::sync::Mutex<HashMap<String, Arc<sqlread::BrowserRole>>> {
    static CACHE: OnceLock<tokio::sync::Mutex<HashMap<String, Arc<sqlread::BrowserRole>>>> = OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

async fn ready(pool: &PgPool, registry: &Registry) -> Result<Arc<sqlread::BrowserRole>, BrowseFail> {
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .map_err(sql_fail)?;
    // More than 48 bytes: `<base>_vitral_browser` does not fit in 63. The body says why (400).
    if let Err(message) = sqlread::browser_role_name(&database) {
        return Err(invalid(message).into());
    }
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool)
        .await
        .map_err(sql_fail)?;
    let key = format!("{database}|{schema}");
    let mut guard = browser_cache().lock().await;
    if let Some(hit) = guard.get(&key) {
        return Ok(hit.clone());
    }
    match sqlread::ensure_browser(pool, registry).await {
        Ok(role) => {
            let role = Arc::new(role);
            guard.insert(key, role.clone());
            Ok(role)
        }
        Err(err) => Err(internal_fail(err)),
    }
}

async fn begin_browser<'a>(
    pool: &PgPool,
    browser: &sqlread::BrowserRole,
    timeout_ms: u64,
    hooks: &TestHooks,
) -> Result<Transaction<'a, Postgres>, BrowseFail> {
    let mut tx = pool.begin().await.map_err(sql_fail)?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    let ms = hooks.statement_ms(timeout_ms);
    sqlx::query(&format!("SET LOCAL statement_timeout = '{ms}ms'"))
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    sqlx::query("SET LOCAL lock_timeout = '1s'")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&browser.role)))
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    sqlx::query(&format!(
        "SET LOCAL search_path = {}",
        quote_ident(&browser.read_schema)
    ))
    .execute(&mut *tx)
    .await
    .map_err(sql_fail)?;
    if let Some(secs) = hooks.sleep_secs() {
        sqlx::query("SELECT pg_sleep($1)")
            .bind(secs)
            .execute(&mut *tx)
            .await
            .map_err(sql_fail)?;
    }
    Ok(tx)
}

async fn fetch_all(
    tx: &mut Transaction<'_, Postgres>,
    sql: &str,
    params: &[Param],
) -> Result<Vec<sqlx::postgres::PgRow>, BrowseFail> {
    let mut query = sqlx::query(sql);
    for param in params {
        query = match param {
            Param::Text(value) => query.bind(value),
            Param::Numeric(value) => query.bind(value),
            Param::Bool(value) => query.bind(*value),
            Param::TextArray(value) => query.bind(value),
            Param::NumericArray(value) => query.bind(value),
        };
    }
    query.fetch_all(&mut **tx).await.map_err(sql_fail)
}

fn take<'r, T>(row: &'r sqlx::postgres::PgRow, idx: &mut usize) -> Result<T, BrowseFail>
where
    T: sqlx::Decode<'r, Postgres> + sqlx::Type<Postgres>,
{
    let value = row.try_get(*idx).map_err(sql_fail)?;
    *idx += 1;
    Ok(value)
}

fn text_cell(value: Option<String>, preview: Option<String>, bytes: Option<i32>, sql_type: SqlType) -> Cell {
    if let Some(value) = value {
        return Cell::Text(value);
    }
    if let (Some(preview), Some(bytes)) = (preview, bytes)
        && bytes > TRUNCATION_BYTES as i32
    {
        return Cell::Trunc {
            preview,
            bytes: bytes as u64,
            sql_type,
        };
    }
    Cell::Null
}

fn json_cell(value: Option<Value>, preview: Option<String>, bytes: Option<i32>) -> Cell {
    if let Some(value) = value {
        return if value.is_null() {
            Cell::Null
        } else {
            Cell::Json(value)
        };
    }
    if let (Some(preview), Some(bytes)) = (preview, bytes)
        && bytes > TRUNCATION_BYTES as i32
    {
        return Cell::Trunc {
            preview,
            bytes: bytes as u64,
            sql_type: SqlType::Jsonb,
        };
    }
    Cell::Null
}

struct Decoded {
    id: String,
    cells: Vec<Cell>,
    sort_key: Option<CursorKey>,
}

fn decode_cell(row: &sqlx::postgres::PgRow, idx: &mut usize, col: &ColumnInfo) -> Result<Cell, BrowseFail> {
    match col.sql_type {
        SqlType::Numeric => {
            let value: Option<String> = take(row, idx)?;
            Ok(value.map(Cell::Num).unwrap_or(Cell::Null))
        }
        SqlType::Boolean => {
            let value: Option<bool> = take(row, idx)?;
            Ok(value.map(Cell::Bool).unwrap_or(Cell::Null))
        }
        SqlType::Text if col.name == "id" => {
            let value: String = take(row, idx)?;
            Ok(Cell::Text(value))
        }
        SqlType::Text => {
            let value: Option<String> = take(row, idx)?;
            let preview: Option<String> = take(row, idx)?;
            let bytes: Option<i32> = take(row, idx)?;
            Ok(text_cell(value, preview, bytes, SqlType::Text))
        }
        SqlType::Jsonb => {
            let value: Option<Value> = take(row, idx)?;
            let preview: Option<String> = take(row, idx)?;
            let bytes: Option<i32> = take(row, idx)?;
            Ok(json_cell(value, preview, bytes))
        }
    }
}

fn key_from_cell(cell: &Cell) -> Result<Option<CursorKey>, BrowseFail> {
    match cell {
        Cell::Null => Ok(None),
        Cell::Text(value) | Cell::Num(value) => Ok(Some(CursorKey::Text(value.clone()))),
        Cell::Bool(value) => Ok(Some(CursorKey::Bool(*value))),
        Cell::Json(_) | Cell::Trunc { .. } | Cell::Masked { .. } => Err(internal_fail("the sort cell is not a simple value")),
    }
}

fn decode_row(
    row: &sqlx::postgres::PgRow,
    view: &ViewMeta,
    built: &BuiltQuery,
    sort: &ColumnInfo,
) -> Result<Decoded, BrowseFail> {
    let mut idx = 0;
    let mut cells = Vec::with_capacity(built.columns.len());
    let mut id = None;
    let mut projected_key = None;
    for name in &built.columns {
        let col = column(view, name)?;
        let cell = decode_cell(row, &mut idx, col)?;
        if name == "id"
            && let Cell::Text(text) = &cell
        {
            id = Some(text.clone());
        }
        if !built.raw_sort && sort.name != "id" && name == &sort.name {
            projected_key = Some(key_from_cell(&cell)?);
        }
        cells.push(cell);
    }
    let sort_key = if built.raw_sort {
        match sort.sql_type {
            SqlType::Text => {
                let probe: Option<String> = take(row, &mut idx)?;
                let _bytes: Option<i32> = take(row, &mut idx)?;
                Ok(probe.map(CursorKey::Text))
            }
            SqlType::Numeric => {
                let value: Option<String> = take(row, &mut idx)?;
                Ok(value.map(CursorKey::Text))
            }
            SqlType::Boolean => {
                let value: Option<bool> = take(row, &mut idx)?;
                Ok(value.map(CursorKey::Bool))
            }
            SqlType::Jsonb => Err(internal_fail("jsonb is not sortable")),
        }?
    } else if sort.name == "id" {
        None
    } else {
        projected_key.unwrap_or(None)
    };
    if built.raw_id {
        id = Some(take(row, &mut idx)?);
    }
    let Some(id) = id else {
        return Err(internal_fail("the row has no id"));
    };
    let sort_key = if sort.name == "id" {
        Some(CursorKey::Text(id.clone()))
    } else {
        sort_key
    };
    Ok(Decoded { id, cells, sort_key })
}

fn table_meta(name: &str, schema: &str, def: &ViewDef, declared: bool, implicit: Option<String>) -> ViewMeta {
    ViewMeta {
        table: name.to_string(),
        schema: schema.to_string(),
        view: def.name.clone(),
        columns: def.columns.iter().map(|column| column_info(column, declared)).collect(),
        declared,
        implicit_table: implicit,
    }
}

fn planned_views(
    registry: &Registry,
    browser: &sqlread::BrowserRole,
) -> (Vec<ViewDef>, Vec<String>) {
    let tables = registry
        .tables()
        .map(|(name, schema)| (name.clone(), schema.clone()))
        .collect();
    sqlread::plan_views(&browser.engine_schema, &browser.read_schema, &tables)
}

async fn loose_names(pool: &PgPool) -> Result<Vec<String>, BrowseFail> {
    let mut tx = pool.begin().await.map_err(sql_fail)?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    let cap = CATALOG_NAME_CAP;
    let names: Vec<String> = sqlx::query_scalar(&format!(
        "WITH RECURSIVE names AS ( \
            SELECT min(table_name) AS table_name, 1 AS n FROM documents \
            UNION ALL \
            SELECT (SELECT min(d.table_name) FROM documents d WHERE d.table_name > names.table_name), \
                   names.n + 1 \
            FROM names \
            WHERE names.table_name IS NOT NULL AND names.n < {cap} \
         ) \
         SELECT table_name FROM names WHERE table_name IS NOT NULL LIMIT {cap}"
    ))
    .fetch_all(&mut *tx)
    .await
    .map_err(sql_fail)?;
    tx.commit().await.map_err(sql_fail)?;
    Ok(names)
}

/// Engine role, read-only: `statement_timeout` 5 s and `lock_timeout` 1 s.
///
/// A `57014` or `55P03` is mapped by [`sql_fail`] to 504 `query_timeout`. The catalog estimate
/// and the count do not become null for that: only missing statistics (a negative `reltuples`) leave
/// the number null. The exact count is the one that responds 200.
async fn begin_engine_read<'a>(pool: &PgPool) -> Result<Transaction<'a, Postgres>, BrowseFail> {
    let mut tx = pool.begin().await.map_err(sql_fail)?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    sqlx::query("SET LOCAL lock_timeout = '1s'")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    Ok(tx)
}

#[derive(sqlx::FromRow)]
struct NameStats {
    reltuples: f64,
    n_distinct: Option<f64>,
    mcv_values: Option<Vec<String>>,
    mcv_freqs: Option<Vec<f64>>,
}

async fn load_stats(pool: &PgPool) -> Result<TableStats, BrowseFail> {
    // `most_common_vals` is `anyarray`. PG rejects a direct `::text[]`; `::text::text[]`
    // re-parses the array literal.
    let mut tx = begin_engine_read(pool).await?;
    let row = sqlx::query_as::<_, NameStats>(
        "SELECT c.reltuples::float8 AS reltuples, s.n_distinct::float8 AS n_distinct, \
                s.most_common_vals::text::text[] AS mcv_values, \
                s.most_common_freqs::float8[] AS mcv_freqs \
           FROM pg_class c \
           JOIN pg_namespace n ON n.oid = c.relnamespace \
           LEFT JOIN pg_stats s \
             ON s.schemaname = n.nspname AND s.tablename = c.relname AND s.attname = 'table_name' \
          WHERE n.nspname = current_schema() AND c.relname = 'documents'",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(sql_fail)?;
    tx.commit().await.map_err(sql_fail)?;
    let Some(NameStats {
        reltuples,
        n_distinct,
        mcv_values: values,
        mcv_freqs: freqs,
    }) = row else {
        return Ok(TableStats {
            reltuples: -1.0,
            n_distinct: None,
            mcv: Vec::new(),
        });
    };
    let values = values.unwrap_or_default();
    let freqs = freqs.unwrap_or_default();
    let mcv = values
        .into_iter()
        .zip(freqs)
        .collect();
    Ok(TableStats {
        reltuples,
        n_distinct,
        mcv,
    })
}

fn info_from(
    name: &str,
    declared: bool,
    strict: Option<bool>,
    def: &ViewDef,
    indexes: Vec<IndexInfo>,
    estimated_rows: Option<u64>,
    registry: &Registry,
) -> Option<TableInfo> {
    let mut access = crate::databrowse_write::table_policy(name, registry);
    // Hidden tables are not listed. Reading that name is `unknown_table`.
    if access == TableAccess::Hidden {
        return None;
    }
    // `_documents` can be read and not written. The catalog says read_only for the UI
    // lock. `table_policy` stays normal: a write responds 400, not 403.
    if name == sqlread::ALL_VIEW {
        access = TableAccess::ReadOnly;
    }
    Some(TableInfo {
        name: name.to_string(),
        declared,
        strict,
        columns: def.columns.iter().map(|column| column_info(column, declared)).collect(),
        indexes,
        estimated_rows,
        access,
    })
}

async fn resolve_view(
    pool: &PgPool,
    registry: &Registry,
    browser: &sqlread::BrowserRole,
    table: &str,
) -> Result<ViewMeta, BrowseFail> {
    if table.is_empty() || has_nul(table) {
        return Err(ApiError::new(ErrorCode::UnknownTable, "unknown table").into());
    }
    if crate::databrowse_write::table_policy(table, registry) == TableAccess::Hidden {
        return Err(ApiError::new(ErrorCode::UnknownTable, "unknown table").into());
    }
    let (views, _) = planned_views(registry, browser);
    if table == sqlread::ALL_VIEW {
        let Some(def) = views.iter().find(|view| view.name == sqlread::ALL_VIEW) else {
            return Err(internal_fail("the _documents view is missing"));
        };
        return Ok(table_meta(table, &browser.read_schema, def, false, None));
    }
    if registry.table(table).is_some() {
        let Some(def) = views.iter().find(|view| view.name == table) else {
            return Err(ApiError::new(ErrorCode::UnknownTable, "unknown table").into());
        };
        return Ok(table_meta(table, &browser.read_schema, def, true, None));
    }
    if undeclared_table_exists(pool, table).await? {
        let Some(def) = views.iter().find(|view| view.name == sqlread::ALL_VIEW) else {
            return Err(internal_fail("the _documents view is missing"));
        };
        return Ok(table_meta(
            table,
            &browser.read_schema,
            def,
            false,
            Some(table.to_string()),
        ));
    }
    Err(ApiError::new(ErrorCode::UnknownTable, "unknown table").into())
}

/// A table without `defineTable`. Engine role, name only, same as the catalog.
///
/// `EXISTS` uses the `documents` index (`table_name`, `id`). It does not walk the list of 1000
/// names: a table past that cap can still be opened. `57014` and `55P03` are
/// 504 `query_timeout`.
async fn undeclared_table_exists(pool: &PgPool, table: &str) -> Result<bool, BrowseFail> {
    let mut tx = begin_engine_read(pool).await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM documents WHERE table_name = $1)")
        .bind(table)
        .fetch_one(&mut *tx)
        .await
        .map_err(sql_fail)?;
    tx.commit().await.map_err(sql_fail)?;
    Ok(exists)
}

/// Catalog. Runs as the engine role: names and estimates, never rows.
pub async fn query_tables(
    pool: &PgPool,
    registry: &Registry,
    capabilities: EngineCapabilities,
) -> Result<TablesResponse, BrowseFail> {
    let browser = ready(pool, registry).await?;
    let (views, skipped) = planned_views(registry, browser.as_ref());
    let names = loose_names(pool).await?;
    let stats = load_stats(pool).await?;
    let documents = views
        .iter()
        .find(|view| view.name == sqlread::ALL_VIEW)
        .ok_or_else(|| internal_fail("the _documents view is missing"))?;
    let mut tables = Vec::new();
    if let Some(info) = info_from(
        sqlread::ALL_VIEW,
        false,
        None,
        documents,
        Vec::new(),
        estimate_all(&stats),
        registry,
    ) {
        tables.push(info);
    }
    for (name, schema) in registry.tables() {
        let Some(def) = views.iter().find(|view| view.name == *name) else {
            continue;
        };
        let indexes = registry
            .indexes_for(name)
            .into_iter()
            .map(|(index, fields)| IndexInfo { name: index, fields })
            .collect();
        if let Some(info) = info_from(
            name,
            true,
            Some(schema.strict),
            def,
            indexes,
            estimate_rows(name, &stats),
            registry,
        ) {
            tables.push(info);
        }
    }
    let mut undeclared: Vec<&String> = names
        .iter()
        .filter(|name| *name != sqlread::ALL_VIEW && registry.table(name).is_none())
        .collect();
    undeclared.sort();
    for name in undeclared {
        if let Some(info) = info_from(
            name,
            false,
            None,
            documents,
            Vec::new(),
            estimate_rows(name, &stats),
            registry,
        ) {
            tables.push(info);
        }
    }
    Ok(TablesResponse {
        tables,
        skipped: omit_hidden_skipped(skipped),
        server_time: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        capabilities,
    })
}

fn finish_page(
    view: &ViewMeta,
    req: &RowsRequest,
    mut decoded: Vec<Decoded>,
    started: Instant,
) -> Result<RowsResponse, BrowseFail> {
    let has_more = decoded.len() > usize::from(req.limit);
    if has_more {
        decoded.truncate(usize::from(req.limit));
    }
    let next_cursor = if has_more {
        let last = decoded.last().ok_or_else(|| internal_fail("empty page with a cursor"))?;
        Some(next_cursor(view, req, last.sort_key.clone(), &last.id)?)
    } else {
        None
    };
    let rows = decoded
        .into_iter()
        .map(|row| DataRow {
            id: row.id,
            cells: row.cells,
        })
        .collect();
    Ok(RowsResponse {
        columns: Vec::new(),
        rows,
        next_cursor,
        elapsed_ms: elapsed_ms(started),
    })
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn query_indexed(
    tx: &mut Transaction<'_, Postgres>,
    view: &ViewMeta,
    req: &RowsRequest,
    browser: &sqlread::BrowserRole,
    started: Instant,
) -> Result<RowsResponse, BrowseFail> {
    let sort = resolve_sort(view, req)?;
    let cursor = match &req.cursor {
        Some(raw) => Some(decode_cursor(raw, view, req)?),
        None => None,
    };
    let table_name = view.implicit_table.as_deref().unwrap_or(view.table.as_str());
    let keys = id_keyset_sql(
        &browser.engine_schema,
        table_name,
        req.tenant_id.as_deref(),
        cursor.as_ref().map(|cursor| cursor.id.as_str()),
        sort.dir,
        req.limit,
    )?;
    let key_rows = fetch_all(tx, &keys.sql, &keys.params).await?;
    let mut ids = Vec::with_capacity(key_rows.len());
    for row in &key_rows {
        ids.push(row.try_get::<String, _>(0).map_err(sql_fail)?);
    }
    let has_more = ids.len() > usize::from(req.limit);
    if has_more {
        ids.truncate(usize::from(req.limit));
    }
    let mut decoded = Vec::new();
    if !ids.is_empty() {
        let fetch = build_ids_fetch(view, req, &ids)?;
        let rows = fetch_all(tx, &fetch.sql, &fetch.params).await?;
        for row in &rows {
            decoded.push(decode_row(row, view, &fetch, sort.col)?);
        }
        decoded.sort_by_key(|row| {
            ids.iter()
                .position(|id| id == &row.id)
                .unwrap_or(usize::MAX)
        });
    }
    let next_cursor = if has_more {
        let last = ids.last().ok_or_else(|| internal_fail("empty page with a cursor"))?;
        Some(next_cursor(
            view,
            req,
            Some(CursorKey::Text(last.clone())),
            last,
        )?)
    } else {
        None
    };
    let columns = resolve_projection(view, req)?
        .into_iter()
        .map(|col| col.name.clone())
        .collect();
    Ok(RowsResponse {
        columns,
        rows: decoded
            .into_iter()
            .map(|row| DataRow {
                id: row.id,
                cells: row.cells,
            })
            .collect(),
        next_cursor,
        elapsed_ms: elapsed_ms(started),
    })
}

async fn query_scanned(
    tx: &mut Transaction<'_, Postgres>,
    view: &ViewMeta,
    req: &RowsRequest,
    started: Instant,
) -> Result<RowsResponse, BrowseFail> {
    let built = rows_query(view, req)?;
    let sort = resolve_sort(view, req)?;
    let rows = fetch_all(tx, &built.sql, &built.params).await?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        decoded.push(decode_row(row, view, &built, sort.col)?);
    }
    let mut page = finish_page(view, req, decoded, started)?;
    page.columns = built.columns;
    Ok(page)
}

/// A page. Used by the route and by the cloud-role test. `hooks`: the engine's (default without one).
pub async fn query_rows(
    pool: &PgPool,
    registry: &Registry,
    table: &str,
    req: &RowsRequest,
    hooks: &TestHooks,
) -> Result<RowsResponse, BrowseFail> {
    reject_nul_rows(req)?;
    let started = Instant::now();
    let browser = ready(pool, registry).await?;
    let view = resolve_view(pool, registry, browser.as_ref(), table).await?;
    let mut tx = begin_browser(pool, browser.as_ref(), ROWS_TIMEOUT_MS, hooks).await?;
    let page = if id_index_page(&view, req)? {
        query_indexed(&mut tx, &view, req, browser.as_ref(), started).await?
    } else {
        query_scanned(&mut tx, &view, req, started).await?
    };
    tx.commit().await.map_err(sql_fail)?;
    Ok(page)
}

/// A full row, untruncated. More than 4 MiB is `row_too_large`.
pub async fn query_row(
    pool: &PgPool,
    registry: &Registry,
    table: &str,
    id: &str,
    hooks: &TestHooks,
) -> Result<RowResponse, BrowseFail> {
    if has_nul(id) {
        return Err(invalid("the text contains a null byte").into());
    }
    let browser = ready(pool, registry).await?;
    let view = resolve_view(pool, registry, browser.as_ref(), table).await?;
    let built = row_sql(&view, &browser.engine_schema, id)?;
    let mut tx = begin_browser(pool, browser.as_ref(), ROW_TIMEOUT_MS, hooks).await?;
    let rows = fetch_all(&mut tx, &built.sql, &built.params).await?;
    tx.commit().await.map_err(sql_fail)?;
    if rows.len() > 1 {
        return Err(invalid("the id is not unique in this table").into());
    }
    let Some(row) = rows.first() else {
        return Err(ApiError::new(ErrorCode::RowNotFound, "the row is not there").into());
    };
    let id: String = row.try_get(0).map_err(sql_fail)?;
    let tenant_id: String = row.try_get(1).map_err(sql_fail)?;
    let bytes: Option<i32> = row.try_get(2).map_err(sql_fail)?;
    let bytes = i64::from(bytes.unwrap_or(0));
    if bytes > ROW_MAX_BYTES {
        return Err(ApiError::new(ErrorCode::RowTooLarge, "the row exceeds 4 MiB").into());
    }
    let values: Value = row.try_get(3).map_err(sql_fail)?;
    let Some(values) = values.as_object().cloned() else {
        return Err(internal_fail("the document is not an object"));
    };
    let version: i64 = row.try_get(4).map_err(sql_fail)?;
    Ok(RowResponse {
        id,
        tenant_id,
        values,
        bytes: u64::try_from(bytes).unwrap_or(0),
        version,
    })
}

/// Count. The estimate comes from the catalog (engine role). The exact count reads the view with the
/// browser role. If the exact count times out, the value is null and HTTP is still 200.
/// If the estimate times out, it is 504: a `load_stats` failure does not become null.
pub async fn query_count(
    pool: &PgPool,
    registry: &Registry,
    table: &str,
    req: &CountRequest,
    hooks: &TestHooks,
) -> Result<CountResponse, BrowseFail> {
    reject_nul_count(req)?;
    let browser = ready(pool, registry).await?;
    let view = resolve_view(pool, registry, browser.as_ref(), table).await?;
    let plan = build_count_query(&view, req)?;
    match plan {
        CountPlan::NoEstimate => Ok(CountResponse {
            value: None,
            exact: false,
            capped: false,
        }),
        CountPlan::Estimate => {
            let stats = load_stats(pool).await?;
            let value = if table == sqlread::ALL_VIEW {
                estimate_all(&stats)
            } else {
                estimate_rows(table, &stats)
            };
            Ok(CountResponse {
                value,
                exact: false,
                capped: false,
            })
        }
        CountPlan::Exact(built) => {
            let mut tx = match begin_browser(pool, browser.as_ref(), COUNT_TIMEOUT_MS, hooks).await
            {
                Err(err) if is_timeout(&err) => return Ok(count_timed_out()),
                other => other?,
            };
            let rows = match fetch_all(&mut tx, &built.sql, &built.params).await {
                Err(err) if is_timeout(&err) => return Ok(count_timed_out()),
                other => other?,
            };
            tx.commit().await.map_err(sql_fail)?;
            let count: i64 = rows
                .first()
                .ok_or_else(|| internal_fail("the count did not return a row"))?
                .try_get(0)
                .map_err(sql_fail)?;
            let count = u64::try_from(count).unwrap_or(0);
            if count >= EXACT_COUNT_SCAN_LIMIT {
                Ok(CountResponse {
                    value: Some(EXACT_COUNT_CAP),
                    exact: true,
                    capped: true,
                })
            } else {
                Ok(CountResponse {
                    value: Some(count),
                    exact: true,
                    capped: false,
                })
            }
        }
    }
}

fn error_response(err: &ApiError) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, Json(err)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    if err.code() == ErrorCode::Unauthorized {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
    }
    if let Some(seconds) = err.error.retry_after
        && let Ok(value) = header::HeaderValue::from_str(&seconds.to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn internal_response() -> Response {
    let body = serde_json::json!({
        "error": { "code": "internal", "message": "internal error" }
    });
    let mut response = (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    response
}

fn ok_response<T: Serialize>(body: &T) -> Response {
    let mut response = Json(body).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    response
}

fn fail_response(err: BrowseFail) -> Response {
    match err {
        BrowseFail::Api(err) => error_response(&err),
        BrowseFail::Internal => internal_response(),
    }
}

/// Why [`resolve_caller`] rejected the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerFail {
    /// The credential is missing, does not match, is revoked, or is not of this family.
    Unauthorized,
    /// A valid credential that looks like it came from a browser.
    Forbidden,
    /// Could not read `admin_keys`.
    Unavailable,
    /// `VITRAL_ADMIN_TOKEN` is unset: the routes do not exist.
    NotMounted,
}

/// Who is calling `/admin/data/*`. Built by [`resolve_caller`] and the extractor.
/// `X-Vitral-Actor` does not enter here. The audit reads [`DataCaller::kind`],
/// [`DataCaller::key_id`], [`DataCaller::key_name`], and [`DataCaller::scopes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataCaller {
    /// `VITRAL_ADMIN_TOKEN`. Reads, and writes when the switch is on.
    AdminToken,
    /// A non-revoked `vak_`. `data:read` and `data:write` can read.
    Key { key_id: String, key_name: String, scopes: Vec<Scope> },
}

/// [`DataCaller`] `kind`, for the audit. [`DataCallerKind::as_str`] is the stable text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataCallerKind {
    AdminToken,
    AdminKey,
}

impl DataCallerKind {
    /// `admin_token` or `vak`. This is what `admin_audit.key_kind` stores.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AdminToken => "admin_token",
            Self::AdminKey => "vak",
        }
    }
}

/// The admin token is the root credential: it reads documents, writes when the switch is on, and sees the
/// redacted view.
const ADMIN_SCOPES: [Scope; 3] = [Scope::DataRead, Scope::DataWrite, Scope::AuthAdmin];

impl DataCaller {
    pub fn kind(&self) -> DataCallerKind {
        match self {
            Self::AdminToken => DataCallerKind::AdminToken,
            Self::Key { .. } => DataCallerKind::AdminKey,
        }
    }

    pub fn key_id(&self) -> Option<&str> {
        match self {
            Self::AdminToken => None,
            Self::Key { key_id, .. } => Some(key_id),
        }
    }

    pub fn key_name(&self) -> Option<&str> {
        match self {
            Self::AdminToken => None,
            Self::Key { key_name, .. } => Some(key_name),
        }
    }

    pub fn scopes(&self) -> &[Scope] {
        match self {
            Self::AdminToken => &ADMIN_SCOPES,
            Self::Key { scopes, .. } => scopes,
        }
    }

    /// `data:read` and `data:write` read documents. The admin token does too. `auth:admin` does not.
    pub fn allows_read(&self) -> bool {
        self.scopes().iter().copied().any(Scope::allows_read)
    }

    /// `auth:admin` or the admin token: the redacted view. It does not open documents or writes.
    pub fn allows_auth_admin(&self) -> bool {
        self.scopes().iter().copied().any(Scope::allows_auth_admin)
    }

    /// `actor` (and `key_id`) for the `admin_action` of a reveal. Without the name or `X-Vitral-Actor`.
    fn auth_actor(&self) -> Map<String, Value> {
        let mut meta = Map::new();
        match self {
            Self::AdminToken => {
                meta.insert("actor".into(), Value::from("admin_token"));
            }
            Self::Key { key_id, .. } => {
                meta.insert("actor".into(), Value::from("vak"));
                meta.insert("key_id".into(), Value::from(key_id.as_str()));
            }
        }
        meta
    }

    /// `data:write` only. Does not call [`Self::allows_read`]: a read key does not write.
    pub fn allows_write(&self) -> bool {
        self.scopes().iter().any(|scope| matches!(scope, Scope::DataWrite))
    }

    fn log_label(&self) -> String {
        match self {
            Self::AdminToken => "admin".to_string(),
            Self::Key { key_id, .. } => format!("key:{key_id}"),
        }
    }
}

/// Admin token or a live `vak_` with a data scope or `auth:admin`. The token is compared by SHA-256
/// in constant time. The `vak_` is looked up by hash and the digest is compared the same way.
/// A request that looks like a browser's, with a valid credential, is [`CallerFail::Forbidden`].
pub async fn resolve_caller(engine: &Engine, headers: &HeaderMap) -> Result<DataCaller, CallerFail> {
    let admin = match crate::admin::allowed(engine, headers) {
        Ok(()) => true,
        Err(response) if response.status() == StatusCode::UNAUTHORIZED => false,
        Err(_) => return Err(CallerFail::NotMounted),
    };
    if admin {
        if crate::http_api::is_browser(headers) {
            return Err(CallerFail::Forbidden);
        }
        return Ok(DataCaller::AdminToken);
    }
    let presented = crate::admin::bearer_token(headers);
    let key = match crate::adminkeys::authenticate(engine.pool(), presented).await {
        Ok(key) => key,
        Err(crate::adminkeys::AuthError::Unauthorized) => return Err(CallerFail::Unauthorized),
        Err(crate::adminkeys::AuthError::Unavailable) => return Err(CallerFail::Unavailable),
    };
    let caller = DataCaller::Key { key_id: key.id, key_name: key.name, scopes: key.scopes };
    if !caller.allows_read() && !caller.allows_auth_admin() {
        return Err(CallerFail::Unauthorized);
    }
    if crate::http_api::is_browser(headers) {
        return Err(CallerFail::Forbidden);
    }
    Ok(caller)
}

fn caller_rejection(fail: CallerFail) -> Response {
    match fail {
        CallerFail::Unauthorized => error_response(&ApiError::new(ErrorCode::Unauthorized, "not authorized")),
        CallerFail::Forbidden => {
            error_response(&ApiError::new(ErrorCode::Forbidden, "browser requests are not allowed"))
        }
        CallerFail::Unavailable => internal_response(),
        CallerFail::NotMounted => StatusCode::NOT_FOUND.into_response(),
    }
}

impl FromRequestParts<Arc<Engine>> for DataCaller {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Engine>) -> Result<Self, Self::Rejection> {
        resolve_caller(state, &parts.headers).await.map_err(caller_rejection)
    }
}

fn actor_of(headers: &HeaderMap) -> String {
    let raw = headers
        .get("x-vitral-actor")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("-");
    let mut out = String::new();
    for ch in raw.chars().take(80) {
        if ch.is_control() || ch.is_whitespace() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() { "-".into() } else { out }
}

/// Table or column name in the log. A control character (including a newline) becomes `_`.
/// At most 80 characters: the rest is cut.
fn log_field(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars().take(80) {
        if ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    if out.is_empty() { "-".into() } else { out }
}

fn strip_controls(raw: &str) -> String {
    raw.chars().map(|ch| if ch.is_control() { '_' } else { ch }).collect()
}

fn log_request(
    actor: &str,
    caller: &DataCaller,
    table: &str,
    detail: &str,
    rows: Option<usize>,
    started: Instant,
    outcome: &str,
) {
    let table = log_field(table);
    let detail = strip_controls(detail);
    let rows = rows.map(|n| n.to_string()).unwrap_or_else(|| "-".into());
    let cred = caller.log_label();
    // `actor` is `X-Vitral-Actor` (unverified). `credential` is the key or the admin token.
    eprintln!(
        "data browser: actor={actor} credential={cred} table={table} {detail} rows={rows} ms={} outcome={outcome}",
        elapsed_ms(started)
    );
}

async fn read_body(headers: &HeaderMap, body: Body) -> Result<Vec<u8>, ApiError> {
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && len > MAX_BODY_BYTES as u64
    {
        return Err(invalid("body too large"));
    }
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| invalid("invalid body"))?;
        if buf.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err(invalid("body too large"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, ApiError> {
    if bytes.is_empty() {
        return serde_json::from_slice(b"{}").map_err(|_| invalid("invalid JSON"));
    }
    serde_json::from_slice(bytes).map_err(|_| invalid("invalid JSON"))
}

/// `GET /admin/data/tables`
pub async fn http_tables(State(engine): State<Arc<Engine>>, headers: HeaderMap, caller: DataCaller) -> Response {
    let started = Instant::now();
    let actor = actor_of(&headers);
    let permit = match acquire_permit(&engine).await {
        Ok(permit) => permit,
        Err(err) => {
            log_request(&actor, &caller, "-", "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let registry = engine.registry_snapshot();
    // A data scope sees documents. `auth:admin` (or the admin token) also sees the
    // redacted view, and only when native auth is requested: without it the catalog stays as before.
    let capabilities = engine_capabilities(engine.auth_admin_config().data_browser_writes);
    let outcome = if caller.allows_read() {
        query_tables(engine.pool(), &registry, capabilities).await
    } else {
        Ok(TablesResponse {
            tables: Vec::new(),
            skipped: Vec::new(),
            server_time: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            capabilities,
        })
    };
    let outcome = outcome.map(|mut body| {
        if redacted_visible(&engine, &caller) {
            body.tables.extend(crate::auth_redacted::table_infos());
        }
        body
    });
    drop(permit);
    match outcome {
        Ok(body) => {
            log_request(&actor, &caller, "-", "sort=- filters=-", Some(body.tables.len()), started, "ok");
            ok_response(&body)
        }
        Err(err) => {
            let outcome = match &err {
                BrowseFail::Api(err) => err.code().as_str(),
                BrowseFail::Internal => "internal",
            };
            log_request(&actor, &caller, "-", "sort=- filters=-", None, started, outcome);
            fail_response(err)
        }
    }
}

/// `POST /admin/data/tables/{table}/rows`
pub async fn http_rows(
    State(engine): State<Arc<Engine>>,
    Path(table): Path<String>,
    headers: HeaderMap,
    caller: DataCaller,
    body: Body,
) -> Response {
    let started = Instant::now();
    let actor = actor_of(&headers);
    let bytes = match read_body(&headers, body).await {
        Ok(bytes) => bytes,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let req: RowsRequest = match parse_json(&bytes) {
        Ok(req) => req,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let sort = req
        .sort
        .as_ref()
        .map(|sort| format!("{}/{}", log_field(&sort.column), sort.dir.as_str()))
        .unwrap_or_else(|| "id/asc".into());
    let filters = req
        .filters
        .iter()
        .map(|filter| format!("{}:{}", log_field(&filter.column), filter.op.as_str()))
        .collect::<Vec<_>>()
        .join(",");
    let detail = format!("sort={sort} filters={filters}");
    let permit = match acquire_permit(&engine).await {
        Ok(permit) => permit,
        Err(err) => {
            log_request(&actor, &caller, &table, &detail, None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let registry = engine.registry_snapshot();
    let outcome = match table_route(&engine, &caller, &table) {
        Err(err) => Err(BrowseFail::Api(err)),
        Ok(true) => crate::auth_redacted::rows(&engine, &table, &req).await,
        Ok(false) => {
            query_rows(
                engine.pool(),
                &registry,
                &table,
                &req,
                &engine.data_browser().hooks(),
            )
            .await
        }
    };
    drop(permit);
    match outcome {
        Ok(body) => {
            let n = body.rows.len();
            log_request(&actor, &caller, &table, &detail, Some(n), started, "ok");
            ok_response(&body)
        }
        Err(err) => {
            let outcome = match &err {
                BrowseFail::Api(err) => err.code().as_str(),
                BrowseFail::Internal => "internal",
            };
            log_request(&actor, &caller, &table, &detail, None, started, outcome);
            fail_response(err)
        }
    }
}

/// `GET /admin/data/tables/{table}/rows/{id}`
pub async fn http_row(
    State(engine): State<Arc<Engine>>,
    Path((table, id)): Path<(String, String)>,
    headers: HeaderMap,
    caller: DataCaller,
) -> Response {
    let started = Instant::now();
    let actor = actor_of(&headers);
    let permit = match acquire_permit(&engine).await {
        Ok(permit) => permit,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let registry = engine.registry_snapshot();
    let outcome = match table_route(&engine, &caller, &table) {
        Err(err) => Err(BrowseFail::Api(err)),
        Ok(true) => crate::auth_redacted::row(&engine, &table, &id).await,
        Ok(false) => {
            query_row(
                engine.pool(),
                &registry,
                &table,
                &id,
                &engine.data_browser().hooks(),
            )
            .await
        }
    };
    drop(permit);
    match outcome {
        Ok(body) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", Some(1), started, "ok");
            ok_response(&body)
        }
        Err(err) => {
            let outcome = match &err {
                BrowseFail::Api(err) => err.code().as_str(),
                BrowseFail::Internal => "internal",
            };
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, outcome);
            fail_response(err)
        }
    }
}

/// `POST /admin/data/tables/{table}/count`
pub async fn http_count(
    State(engine): State<Arc<Engine>>,
    Path(table): Path<String>,
    headers: HeaderMap,
    caller: DataCaller,
    body: Body,
) -> Response {
    let started = Instant::now();
    let actor = actor_of(&headers);
    let bytes = match read_body(&headers, body).await {
        Ok(bytes) => bytes,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let req: CountRequest = match parse_json(&bytes) {
        Ok(req) => req,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let permit = match acquire_permit(&engine).await {
        Ok(permit) => permit,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let registry = engine.registry_snapshot();
    let outcome = match table_route(&engine, &caller, &table) {
        Err(err) => Err(BrowseFail::Api(err)),
        Ok(true) => crate::auth_redacted::count(&engine, &table, &req).await,
        Ok(false) => {
            query_count(
                engine.pool(),
                &registry,
                &table,
                &req,
                &engine.data_browser().hooks(),
            )
            .await
        }
    };
    drop(permit);
    match outcome {
        Ok(body) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, "ok");
            ok_response(&body)
        }
        Err(err) => {
            let outcome = match &err {
                BrowseFail::Api(err) => err.code().as_str(),
                BrowseFail::Internal => "internal",
            };
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, outcome);
            fail_response(err)
        }
    }
}

/// The redacted view exists for `auth:admin` (or the admin token) when native auth is requested.
fn redacted_visible(engine: &Engine, caller: &DataCaller) -> bool {
    caller.allows_auth_admin() && engine.auth().native_requested()
}

/// `Ok(true)` if the table is from the redacted view and the caller can see it; `Ok(false)` if it is a
/// document table and the caller can read documents. Anything else is `unknown_table`, same as a hidden table.
fn table_route(engine: &Engine, caller: &DataCaller, table: &str) -> Result<bool, ApiError> {
    let unknown = || ApiError::new(ErrorCode::UnknownTable, "unknown table");
    if crate::auth_redacted::is_table(table) {
        if redacted_visible(engine, caller) { Ok(true) } else { Err(unknown()) }
    } else if caller.allows_read() {
        Ok(false)
    } else {
        Err(unknown())
    }
}

/// `POST /admin/data/tables/{table}/reveal` with `{"id","column"}`. Only `_auth.users` + `email`.
/// The `admin_action` is written before responding; if that fails, 500 with no address.
pub async fn http_reveal(
    State(engine): State<Arc<Engine>>,
    Path(table): Path<String>,
    headers: HeaderMap,
    caller: DataCaller,
    body: Body,
) -> Response {
    let started = Instant::now();
    let actor = actor_of(&headers);
    let route = match table_route(&engine, &caller, &table) {
        Ok(true) => Ok(()),
        // A document table is not revealed.
        Ok(false) => Err(invalid("only email on _auth.users can be revealed")),
        Err(err) => Err(err),
    };
    if let Err(err) = route {
        log_request(&actor, &caller, &table, "reveal", None, started, err.code().as_str());
        return error_response(&err);
    }
    let bytes = match read_body(&headers, body).await {
        Ok(bytes) => bytes,
        Err(err) => {
            log_request(&actor, &caller, &table, "reveal", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            let err = invalid("invalid JSON");
            log_request(&actor, &caller, &table, "reveal", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let permit = match acquire_permit(&engine).await {
        Ok(permit) => permit,
        Err(err) => {
            log_request(&actor, &caller, &table, "reveal", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let outcome = crate::auth_redacted::reveal(&engine, &table, &value, caller.auth_actor()).await;
    drop(permit);
    match outcome {
        Ok(body) => {
            log_request(&actor, &caller, &table, "reveal", Some(1), started, "ok");
            ok_response(&body)
        }
        Err(err) => {
            let outcome = match &err {
                BrowseFail::Api(err) => err.code().as_str(),
                BrowseFail::Internal => "internal",
            };
            log_request(&actor, &caller, &table, "reveal", None, started, outcome);
            fail_response(err)
        }
    }
}

const WRITE_BODY_TOO_BIG: &str = "the body exceeds 1 MiB";

/// `POST /admin/data/tables/{table}/writes`
pub async fn http_writes(
    State(engine): State<Arc<Engine>>,
    Path(table): Path<String>,
    headers: HeaderMap,
    caller: DataCaller,
    body: Body,
) -> Response {
    let started = Instant::now();
    let actor = actor_of(&headers);
    if !engine.auth_admin_config().data_browser_writes {
        log_request(&actor, &caller, &table, "sort=- filters=-", None, started, "writes_disabled");
        return error_response(&writes_disabled());
    }
    if !caller.allows_write() {
        log_request(&actor, &caller, &table, "sort=- filters=-", None, started, "read_only_key");
        return error_response(&read_only_key());
    }
    let bytes = match read_write_body(&headers, body).await {
        Ok(bytes) => bytes,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let request: WriteRequest = match parse_json(&bytes) {
        Ok(request) => request,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    // The registry for this request. `guard_table` re-reads the live one, in case
    // the functions changed before the transaction.
    let registry = engine.registry_snapshot();
    if let Some(err) = reject_write_table(&table, &registry) {
        log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
        return error_response(&err);
    }
    let target = write_target(&table, &registry);
    if let Err(err) = validate_write(&target, &request, bytes.len()) {
        log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
        return error_response(&err);
    }
    if let Err(err) = reject_insert_tenants(&request) {
        log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
        return error_response(&err);
    }
    let permit = match acquire_write_permit(&engine).await {
        Ok(permit) => permit,
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let fields: Vec<Vec<String>> = request.ops.iter().map(field_names).collect();
    let ops = direct_ops(&request, &engine.data_browser().hooks());
    let stamp = AuditStamp {
        key_kind: caller.kind().as_str().to_string(),
        key_id: caller.key_id().map(str::to_string),
        key_name: caller.key_name().map(str::to_string),
        actor: audit_actor(&headers),
        undo_of: None,
        fields,
    };
    let recheck = caller.key_id().map(str::to_string);
    let outcome = direct::apply_audited_writes(
        &engine,
        &table,
        &ops,
        recheck.as_deref(),
        stamp,
    )
    .await;
    drop(permit);
    match outcome {
        Ok(out) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", Some(out.results.len()), started, "ok");
            write_ok(out)
        }
        Err(err) => {
            log_request(&actor, &caller, &table, "sort=- filters=-", None, started, write_outcome(&err));
            write_err_response(err)
        }
    }
}

fn write_ok(out: direct::WriteOut) -> Response {
    let Some(audit_id) = out.audit_id else {
        eprintln!("data browser: the batch left no audit");
        return internal_response();
    };
    let Ok(commit) = u64::try_from(out.commit) else {
        eprintln!("data browser: commit out of range");
        return internal_response();
    };
    ok_response(&WriteResponse {
        results: out
            .results
            .into_iter()
            .map(|result| WriteResult { id: result.id, version: result.version })
            .collect(),
        commit,
        audit_id,
    })
}

async fn read_write_body(headers: &HeaderMap, body: Body) -> Result<Vec<u8>, ApiError> {
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && len > databrowse_write::MAX_WRITE_BODY_BYTES as u64
    {
        return Err(invalid(WRITE_BODY_TOO_BIG));
    }
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| invalid("invalid body"))?;
        if buf.len().saturating_add(chunk.len()) > databrowse_write::MAX_WRITE_BODY_BYTES {
            return Err(invalid(WRITE_BODY_TOO_BIG));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn reject_write_table(table: &str, registry: &Registry) -> Option<ApiError> {
    // `_documents` is not included unless a function names it to authorize:
    // `table_policy` leaves it as normal and `validate_write` responds 400
    // `invalid_request`. The catalog does announce it as `read_only`.
    let protected = matches!(
        databrowse_write::table_policy(table, registry),
        TableAccess::Hidden | TableAccess::ReadOnly | TableAccess::Redacted
    );
    if protected {
        return Some(protected_table());
    }
    if table.as_bytes().contains(&0) {
        return Some(invalid("the text contains a null byte"));
    }
    None
}

fn reject_insert_tenants(request: &WriteRequest) -> Result<(), ApiError> {
    for op in &request.ops {
        if let WriteOp::Insert { document } = op {
            let tenant = document.get("tenantId").and_then(serde_json::Value::as_str).unwrap_or("");
            if !tenant_id_ok(tenant) {
                return Err(schema_violation("tenantId"));
            }
        }
    }
    Ok(())
}

fn field_names(op: &WriteOp) -> Vec<String> {
    match op {
        WriteOp::Insert { document } | WriteOp::Replace { document, .. } => {
            document.keys().cloned().collect()
        }
        WriteOp::Patch { set, unset, .. } => {
            let mut names: Vec<String> = set.keys().cloned().collect();
            names.extend(unset.iter().cloned());
            names
        }
        WriteOp::Delete { .. } => Vec::new(),
    }
}

fn direct_ops(request: &WriteRequest, hooks: &TestHooks) -> Vec<DirectOp> {
    request
        .ops
        .iter()
        .map(|op| match op {
            WriteOp::Insert { document } => {
                let mut document = document.clone();
                document.insert(
                    "id".into(),
                    serde_json::Value::String(new_document_id(hooks)),
                );
                DirectOp::Insert {
                    document: serde_json::Value::Object(document),
                }
            }
            WriteOp::Patch {
                id,
                expected_version,
                set,
                unset,
            } => DirectOp::Patch {
                id: id.clone(),
                expected_version: Some(*expected_version),
                set: set.clone(),
                unset: unset.clone(),
            },
            WriteOp::Replace {
                id,
                expected_version,
                document,
            } => DirectOp::Replace {
                id: id.clone(),
                expected_version: Some(*expected_version),
                document: serde_json::Value::Object(document.clone()),
            },
            WriteOp::Delete { id, expected_version } => DirectOp::Delete {
                id: id.clone(),
                expected_version: *expected_version,
            },
        })
        .collect()
}

/// The same generator as `ctx.newId` (uppercase `ulid`). In debug, a fixed test id.
fn new_document_id(hooks: &TestHooks) -> String {
    match hooks.insert_id() {
        Some(fixed) => fixed.to_string(),
        None => ulid::Ulid::new().to_string(),
    }
}

fn write_outcome(err: &WriteErr) -> &'static str {
    match err {
        WriteErr::Protected => "protected_table",
        WriteErr::AlreadyExists => "already_exists",
        WriteErr::VersionConflict { .. } => "version_conflict",
        WriteErr::Timeout => "query_timeout",
        WriteErr::Schema { .. } => "schema_violation",
        WriteErr::ImmutableField { .. } => "immutable_field",
        WriteErr::Rejected { message, .. } => rejected_name(message),
        WriteErr::ConflictExhausted => "conflict_retry",
        WriteErr::Revoked => "unauthorized",
        WriteErr::SettleFailed { .. } => "commit_pending",
        WriteErr::Internal(_) => "internal",
    }
}

fn rejected_name(message: &str) -> &'static str {
    match message {
        "already exists" => "already_exists",
        "does not exist" => "row_not_found",
        "patch does not change tenantId" => "immutable_field",
        _ => "invalid_request",
    }
}

fn write_err_response(err: WriteErr) -> Response {
    match err {
        WriteErr::Protected => error_response(&protected_table()),
        WriteErr::AlreadyExists => error_response(&already_exists()),
        WriteErr::VersionConflict { op_index, current_version } => {
            let index = u32::try_from(op_index).unwrap_or(u32::MAX);
            error_response(&version_conflict(index, current_version))
        }
        WriteErr::Timeout => error_response(&ApiError::new(
            ErrorCode::QueryTimeout,
            "the query took too long",
        )),
        WriteErr::Schema { message, .. } => error_response(&schema_violation(&schema_path(&message))),
        WriteErr::ImmutableField { field, .. } => error_response(&immutable_field(field)),
        WriteErr::Rejected { message, .. } => error_response(&rejected_api(&message)),
        WriteErr::ConflictExhausted => error_response(&conflict_retry()),
        WriteErr::Revoked => error_response(&ApiError::new(ErrorCode::Unauthorized, "not authorized")),
        WriteErr::SettleFailed { results, audit_id } => commit_pending_response(results, audit_id),
        WriteErr::Internal(_) => {
            eprintln!("data browser: internal write error");
            internal_response()
        }
    }
}

fn rejected_api(message: &str) -> ApiError {
    match message {
        "already exists" => already_exists(),
        "does not exist" => ApiError::new(ErrorCode::RowNotFound, "the row is not there"),
        "patch does not change tenantId" => immutable_field("tenantId"),
        _ => invalid(message),
    }
}

fn schema_path(message: &str) -> String {
    if let Some((_, key)) = message.split_once(": undeclared field: ") {
        return field_path(key);
    }
    if let Some((_, key)) = message.split_once(": missing field ") {
        return field_path(key);
    }
    if let Some((head, _)) = message.split_once(": ")
        && let Some((_, key)) = head.rsplit_once('.')
    {
        return field_path(key);
    }
    field_path(message)
}

fn field_path(key: &str) -> String {
    let key = key.trim();
    if !key.is_empty() && key.len() <= 64 && !key.contains(' ') && !key.as_bytes().contains(&0) {
        key.to_string()
    } else {
        "document".into()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CommitPendingBody {
    error: ErrorBody,
    results: Vec<WriteResult>,
    audit_id: String,
}

fn commit_pending_response(results: Vec<direct::OpResult>, audit_id: Option<String>) -> Response {
    let body = CommitPendingBody {
        error: ErrorBody {
            code: ErrorCode::CommitPending,
            message: "the change may already have been applied".into(),
            retry_after: None,
            path: None,
            op_index: None,
            current_version: None,
        },
        results: results
            .into_iter()
            .map(|result| WriteResult { id: result.id, version: result.version })
            .collect(),
        audit_id: audit_id.unwrap_or_default(),
    };
    let mut response = (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    response
}

fn audit_actor(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("x-vitral-actor").and_then(|value| value.to_str().ok())?;
    let out = sanitize_actor(raw);
    if out.is_empty() { None } else { Some(out) }
}

fn sanitize_actor(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars().take(80) {
        if ch.is_control() || ch.is_whitespace() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuditParams {
    #[serde(default)]
    table: Option<String>,
    #[serde(default)]
    doc_id: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<u16>,
}

#[derive(Debug, sqlx::FromRow)]
struct AuditStored {
    id: String,
    at: chrono::DateTime<chrono::Utc>,
    key_kind: String,
    key_id: Option<String>,
    key_name: Option<String>,
    actor: Option<String>,
    action: String,
    table_name: String,
    doc_id: String,
    tenant_id: Option<String>,
    version_before: Option<i64>,
    version_after: Option<i64>,
    commit_num: i64,
    fields: Vec<String>,
    undo_of: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditItem {
    id: String,
    at: String,
    key_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
    action: String,
    table: String,
    doc_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tenant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version_before: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version_after: Option<i64>,
    commit: i64,
    fields: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    undo_of: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditPage {
    rows: Vec<AuditItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

/// `GET /admin/data/audit`. Reads with `data:read`. Does not return values.
pub(crate) async fn http_audit(
    State(engine): State<Arc<Engine>>,
    headers: HeaderMap,
    caller: DataCaller,
    Query(params): Query<AuditParams>,
) -> Response {
    let started = Instant::now();
    let actor = actor_of(&headers);
    // The write audit is for documents: `auth:admin` does not read it.
    if !caller.allows_read() {
        let err = ApiError::new(ErrorCode::Forbidden, "the key cannot read documents");
        log_request(&actor, &caller, "-", "sort=- filters=-", None, started, err.code().as_str());
        return error_response(&err);
    }
    let permit = match acquire_permit(&engine).await {
        Ok(permit) => permit,
        Err(err) => {
            log_request(&actor, &caller, "-", "sort=- filters=-", None, started, err.code().as_str());
            return error_response(&err);
        }
    };
    let outcome = load_audit(engine.pool(), &params).await;
    drop(permit);
    match outcome {
        Ok(page) => {
            log_request(&actor, &caller, "-", "sort=- filters=-", Some(page.rows.len()), started, "ok");
            ok_response(&page)
        }
        Err(err) => {
            let outcome = match &err {
                BrowseFail::Api(err) => err.code().as_str(),
                BrowseFail::Internal => "internal",
            };
            log_request(&actor, &caller, "-", "sort=- filters=-", None, started, outcome);
            fail_response(err)
        }
    }
}

async fn load_audit(pool: &PgPool, params: &AuditParams) -> Result<AuditPage, BrowseFail> {
    let limit = audit_limit(params.limit)?;
    let table = blank_as_none(params.table.as_deref());
    let doc_id = blank_as_none(params.doc_id.as_deref());
    if table.is_some_and(|text| text.as_bytes().contains(&0))
        || doc_id.is_some_and(|text| text.as_bytes().contains(&0))
    {
        return Err(invalid("the text contains a null byte").into());
    }
    let cursor = match params.cursor.as_deref() {
        Some(text) => Some(decode_audit_cursor(text)?),
        None => None,
    };
    let mut tx = pool.begin().await.map_err(sql_fail)?;
    sqlx::query("SET LOCAL statement_timeout = '5s'")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    sqlx::query("SET LOCAL lock_timeout = '1s'")
        .execute(&mut *tx)
        .await
        .map_err(sql_fail)?;
    let rows: Vec<AuditStored> = sqlx::query_as(
        "SELECT a.id, a.at, a.key_kind, a.key_id, a.key_name, a.actor, a.action, \
                a.table_name, a.doc_id, a.tenant_id, a.version_before, a.version_after, \
                COALESCE(c.num, a.commit) AS commit_num, a.fields, a.undo_of \
         FROM admin_audit a \
         LEFT JOIN commits c ON c.id = a.commit \
         WHERE ($1::text IS NULL OR a.table_name = $1) \
           AND ($2::text IS NULL OR a.doc_id = $2) \
           AND ($3::timestamptz IS NULL OR (a.at, a.id) < ($3, $4)) \
         ORDER BY a.at DESC, a.id DESC \
         LIMIT $5",
    )
    .bind(table)
    .bind(doc_id)
    .bind(cursor.as_ref().map(|item| item.at))
    .bind(cursor.as_ref().map(|item| item.id.as_str()).unwrap_or(""))
    .bind(i64::try_from(limit + 1).unwrap_or(i64::MAX))
    .fetch_all(&mut *tx)
    .await
    .map_err(sql_fail)?;
    tx.commit().await.map_err(sql_fail)?;
    let mut stored = rows;
    let extra = stored.len() > limit;
    if extra {
        stored.truncate(limit);
    }
    let next_cursor = if extra {
        stored.last().map(|row| encode_audit_cursor(row.at, &row.id))
    } else {
        None
    };
    let rows = stored.into_iter().map(audit_item).collect();
    Ok(AuditPage { rows, next_cursor })
}

fn audit_item(row: AuditStored) -> AuditItem {
    AuditItem {
        id: row.id,
        at: row.at.to_rfc3339(),
        key_kind: row.key_kind,
        key_id: row.key_id,
        key_name: row.key_name,
        actor: row.actor,
        action: row.action,
        table: row.table_name,
        doc_id: row.doc_id,
        tenant_id: row.tenant_id,
        version_before: row.version_before,
        version_after: row.version_after,
        commit: row.commit_num,
        fields: row.fields,
        undo_of: row.undo_of,
    }
}

fn audit_limit(limit: Option<u16>) -> Result<usize, ApiError> {
    match limit {
        None => Ok(50),
        Some(value) if (1..=100).contains(&value) => Ok(usize::from(value)),
        Some(_) => Err(invalid("limit must be between 1 and 100")),
    }
}

fn blank_as_none(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.is_empty())
}

struct AuditCursor {
    at: chrono::DateTime<chrono::Utc>,
    id: String,
}

fn decode_audit_cursor(text: &str) -> Result<AuditCursor, ApiError> {
    if text.len() > MAX_CURSOR_BYTES {
        return Err(cursor_invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| cursor_invalid())?;
    let raw = String::from_utf8(bytes).map_err(|_| cursor_invalid())?;
    let Some((micros, id)) = raw.split_once('\n') else {
        return Err(cursor_invalid());
    };
    if id.is_empty() || id.contains('\n') || id.as_bytes().contains(&0) {
        return Err(cursor_invalid());
    }
    let micros: i64 = micros.parse().map_err(|_| cursor_invalid())?;
    let at = chrono::DateTime::from_timestamp_micros(micros).ok_or_else(cursor_invalid)?;
    Ok(AuditCursor { at, id: id.to_string() })
}

fn encode_audit_cursor(at: chrono::DateTime<chrono::Utc>, id: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}\n{id}", at.timestamp_micros()).as_bytes())
}

#[cfg(test)]
mod caller_identity {
    use super::*;

    #[test]
    fn admin_token_exposes_all_three_scopes_without_key() {
        let caller = DataCaller::AdminToken;
        assert_eq!(caller.kind(), DataCallerKind::AdminToken);
        assert_eq!(caller.key_id(), None);
        assert_eq!(caller.key_name(), None);
        assert_eq!(caller.scopes(), &[Scope::DataRead, Scope::DataWrite, Scope::AuthAdmin]);
        assert!(caller.allows_read());
        assert!(caller.allows_write());
        assert!(caller.allows_auth_admin());
        let auth = DataCaller::Key {
            key_id: "01K".into(),
            key_name: "auth".into(),
            scopes: vec![Scope::AuthAdmin],
        };
        assert!(!auth.allows_read());
        assert!(!auth.allows_write());
        assert!(auth.allows_auth_admin());
        assert_eq!(caller.kind().as_str(), "admin_token");
    }

    #[test]
    fn vak_exposes_id_name_and_scope() {
        let read = DataCaller::Key {
            key_id: "01H".into(),
            key_name: "browser".into(),
            scopes: vec![Scope::DataRead],
        };
        assert_eq!(read.kind(), DataCallerKind::AdminKey);
        assert_eq!(read.key_id(), Some("01H"));
        assert_eq!(read.key_name(), Some("browser"));
        assert_eq!(read.scopes(), &[Scope::DataRead]);
        assert!(read.allows_read());
        assert!(!read.allows_write());
        assert_eq!(read.kind().as_str(), "vak");
        let write = DataCaller::Key {
            key_id: "01J".into(),
            key_name: "writer".into(),
            scopes: vec![Scope::DataWrite],
        };
        assert!(write.allows_read());
        assert!(write.allows_write());
        assert_eq!(write.scopes(), &[Scope::DataWrite]);
        assert_eq!(sanitize_actor("Ana\tLopez"), "Ana_Lopez");
        assert_eq!(sanitize_actor("Ana Lopez"), "Ana_Lopez");
        assert_eq!(sanitize_actor("a\nb\u{1}c"), "a_b_c");
        assert_eq!(sanitize_actor(&"x".repeat(100)).chars().count(), 80);
        assert_eq!(schema_path("deals: missing field title"), "title");
        assert_eq!(schema_path("deals: undeclared field: note"), "note");
        assert_eq!(schema_path("deals.status: expected string"), "status");
        assert_eq!(schema_path("tenantId"), "tenantId");
        assert_eq!(schema_path("the document is not an object"), "document");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::json;
    use std::path::PathBuf;

    use crate::registry::V;
    use crate::sqlread::{ColumnType, field_meta};

    fn deals() -> ViewMeta {
        ViewMeta {
            table: "deals".into(),
            schema: "vitral_read".into(),
            view: "deals".into(),
            declared: true,
            implicit_table: None,
            columns: vec![
                ColumnInfo::new("id", SqlType::Text, VKind::System, None, false, true, false),
                ColumnInfo::new(
                    "tenantId",
                    SqlType::Text,
                    VKind::System,
                    None,
                    false,
                    true,
                    false,
                ),
                ColumnInfo::new(
                    "title",
                    SqlType::Text,
                    VKind::String,
                    None,
                    false,
                    false,
                    false,
                ),
                ColumnInfo::new(
                    "amount",
                    SqlType::Numeric,
                    VKind::Number,
                    None,
                    false,
                    false,
                    false,
                ),
                ColumnInfo::new(
                    "open",
                    SqlType::Boolean,
                    VKind::Boolean,
                    None,
                    false,
                    false,
                    false,
                ),
                ColumnInfo::new(
                    "meta",
                    SqlType::Jsonb,
                    VKind::Object,
                    None,
                    false,
                    false,
                    false,
                ),
                ColumnInfo::new(
                    "_doc",
                    SqlType::Jsonb,
                    VKind::System,
                    None,
                    false,
                    true,
                    true,
                ),
            ],
        }
    }

    fn filt(column: &str, op: FilterOp, value: Option<Value>) -> Filter {
        Filter {
            column: column.into(),
            op,
            value,
        }
    }

    fn req_filter(column: &str, op: FilterOp, value: Option<Value>) -> RowsRequest {
        RowsRequest {
            filters: vec![filt(column, op, value)],
            ..RowsRequest::default()
        }
    }

    #[track_caller]
    fn ok(view: &ViewMeta, req: &RowsRequest) -> BuiltQuery {
        build_rows_query(view, req, None).unwrap_or_else(|err| panic!("{err}"))
    }

    #[test]
    fn mapping_of_each_validator() {
        fn check(v: &V, ty: ColumnType, kind: VKind, table: Option<&str>, optional: bool) {
            let meta = field_meta(v);
            assert_eq!(meta.column_type, ty, "{v:?} {meta:?}");
            assert_eq!(meta.kind, kind, "{v:?}");
            assert_eq!(meta.ref_table.as_deref(), table, "{v:?}");
            assert_eq!(meta.optional, optional, "{v:?}");
            let sql = SqlType::from(meta.column_type);
            assert_eq!(is_sortable(sql), sql != SqlType::Jsonb);
        }

        check(&V::String, ColumnType::Text, VKind::String, None, false);
        check(
            &V::Id("users".into()),
            ColumnType::Text,
            VKind::Id,
            Some("users"),
            false,
        );
        check(&V::Number, ColumnType::Numeric, VKind::Number, None, false);
        check(&V::Int64, ColumnType::Numeric, VKind::Int64, None, false);
        check(
            &V::Boolean,
            ColumnType::Boolean,
            VKind::Boolean,
            None,
            false,
        );
        check(
            &V::Literal(json!("lead")),
            ColumnType::Text,
            VKind::Literal,
            None,
            false,
        );
        check(
            &V::Literal(json!(3)),
            ColumnType::Numeric,
            VKind::Literal,
            None,
            false,
        );
        check(
            &V::Literal(json!(true)),
            ColumnType::Boolean,
            VKind::Literal,
            None,
            false,
        );
        check(
            &V::Literal(Value::Null),
            ColumnType::Jsonb,
            VKind::Literal,
            None,
            true,
        );
        check(&V::Null, ColumnType::Jsonb, VKind::Null, None, true);
        check(
            &V::Array(Box::new(V::String)),
            ColumnType::Jsonb,
            VKind::Array,
            None,
            false,
        );
        check(
            &V::Object(std::collections::BTreeMap::from([("a".into(), V::String)])),
            ColumnType::Jsonb,
            VKind::Object,
            None,
            false,
        );
        check(
            &V::Record(Box::new(V::Number)),
            ColumnType::Jsonb,
            VKind::Record,
            None,
            false,
        );
        check(&V::Any, ColumnType::Jsonb, VKind::Any, None, false);
        check(
            &V::Optional(Box::new(V::Boolean)),
            ColumnType::Boolean,
            VKind::Boolean,
            None,
            true,
        );
        check(
            &V::Optional(Box::new(V::Id("users".into()))),
            ColumnType::Text,
            VKind::Id,
            Some("users"),
            true,
        );
        let literals = V::Union(vec![V::Literal(json!("a")), V::Literal(json!("b"))]);
        check(&literals, ColumnType::Text, VKind::Union, None, false);
        let with_null = V::Union(vec![
            V::Literal(json!("lead")),
            V::Literal(json!("won")),
            V::Null,
        ]);
        check(&with_null, ColumnType::Text, VKind::Union, None, true);
        check(
            &V::Union(vec![V::String, V::Number]),
            ColumnType::Jsonb,
            VKind::Union,
            None,
            false,
        );
        check(
            &V::Optional(Box::new(V::Union(vec![V::String, V::Null]))),
            ColumnType::Text,
            VKind::Union,
            None,
            true,
        );

        assert!(filter_ops(SqlType::Text).contains(&FilterOp::Contains));
        assert!(!filter_ops(SqlType::Numeric).contains(&FilterOp::Contains));
        assert!(!filter_ops(SqlType::Boolean).contains(&FilterOp::Eq));
        assert_eq!(
            filter_ops(SqlType::Jsonb),
            &[FilterOp::IsNull, FilterOp::NotNull]
        );
    }

    #[test]
    fn doc_hidden_only_if_table_is_declared() {
        let doc = ViewColumn {
            name: "_doc".into(),
            column_type: ColumnType::Jsonb,
            kind: VKind::System,
            ref_table: None,
            optional: false,
            system: true,
        };
        assert!(column_info(&doc, true).hidden_by_default);
        assert!(!column_info(&doc, false).hidden_by_default);
        assert!(!column_info(&doc, true).sortable);
        let id = ViewColumn {
            name: "id".into(),
            column_type: ColumnType::Text,
            kind: VKind::System,
            ref_table: None,
            optional: false,
            system: true,
        };
        assert!(!column_info(&id, true).hidden_by_default);
        assert_eq!(column_info(&id, true).filter_ops, filter_ops(SqlType::Text));
    }

    #[test]
    fn default_page() {
        let built = ok(&deals(), &RowsRequest::default());
        assert_eq!(
            built.columns,
            vec!["id", "tenantId", "title", "amount", "open", "meta"]
        );
        assert!(!built.raw_sort);
        assert!(!built.raw_id);
        assert!(built.params.is_empty());
        assert_eq!(
            built.sql,
            "WITH page AS (SELECT \"id\", \"tenantId\", \"title\", \"amount\", \"open\", \"meta\" FROM \"vitral_read\".\"deals\" ORDER BY \"id\" ASC LIMIT 101) SELECT page.\"id\" AS \"id\", CASE WHEN octet_length(page.\"tenantId\") > 10240 THEN NULL ELSE page.\"tenantId\" END AS \"tenantId\", CASE WHEN octet_length(page.\"tenantId\") > 10240 THEN left(page.\"tenantId\", 10240) END AS \"tenantId__preview\", octet_length(page.\"tenantId\") AS \"tenantId__bytes\", CASE WHEN octet_length(page.\"title\") > 10240 THEN NULL ELSE page.\"title\" END AS \"title\", CASE WHEN octet_length(page.\"title\") > 10240 THEN left(page.\"title\", 10240) END AS \"title__preview\", octet_length(page.\"title\") AS \"title__bytes\", page.\"amount\"::text AS \"amount\", page.\"open\" AS \"open\", CASE WHEN octet_length(page.\"meta\"::text) > 10240 THEN NULL ELSE page.\"meta\" END AS \"meta\", CASE WHEN octet_length(page.\"meta\"::text) > 10240 THEN left(page.\"meta\"::text, 10240) ELSE NULL END AS \"meta__preview\", octet_length(page.\"meta\"::text) AS \"meta__bytes\" FROM page"
        );
        assert!(!built.sql.contains("\"_doc\""));
        assert!(!built.sql.contains("NULLS"));
        assert!(!built.sql.contains("octet_length(page.\"id\")"));
        assert!(!built.sql.contains("pg_column_size"));
        assert!(!built.sql.contains("LIMIT $"));
    }

    #[test]
    fn json_does_not_use_compressed_size() {
        let view = deals();
        for columns in [
            Some(vec!["meta".into()]),
            Some(vec!["_doc".into()]),
            Some(vec!["meta".into(), "_doc".into()]),
        ] {
            let built = ok(
                &view,
                &RowsRequest {
                    columns,
                    ..RowsRequest::default()
                },
            );
            assert!(
                !built.sql.contains("pg_column_size"),
                "jsonb must not be measured compressed:\n{}",
                built.sql
            );
            for name in &built.columns {
                let col = view.columns.iter().find(|col| &col.name == name).unwrap();
                if col.sql_type == SqlType::Jsonb {
                    let q = format!("octet_length(page.\"{name}\"::text)");
                    assert!(
                        built.sql.contains(&q),
                        "{name} should be measured with {q}\n{}",
                        built.sql
                    );
                }
            }
        }
    }

    #[test]
    fn each_operator_by_type() {
        let view = deals();
        let types = [
            SqlType::Text,
            SqlType::Numeric,
            SqlType::Boolean,
            SqlType::Jsonb,
        ];
        let ops = [
            FilterOp::Eq,
            FilterOp::Neq,
            FilterOp::Gt,
            FilterOp::Gte,
            FilterOp::Lt,
            FilterOp::Lte,
            FilterOp::In,
            FilterOp::Contains,
            FilterOp::StartsWith,
            FilterOp::IsNull,
            FilterOp::NotNull,
            FilterOp::IsTrue,
            FilterOp::IsFalse,
        ];
        for sql_type in types {
            let name = match sql_type {
                SqlType::Text => "title",
                SqlType::Numeric => "amount",
                SqlType::Boolean => "open",
                SqlType::Jsonb => "meta",
            };
            for op in ops {
                let value = sample_value(sql_type, op);
                let result = build_rows_query(&view, &req_filter(name, op, value), None);
                if filter_ops(sql_type).contains(&op) {
                    let built = result.unwrap_or_else(|err| panic!("{sql_type:?} {op:?}: {err}"));
                    let snippet = sql_snippet(sql_type, op);
                    assert!(
                        built.sql.contains(snippet),
                        "{sql_type:?} {op:?}\n{}\nmissing {snippet}",
                        built.sql
                    );
                } else {
                    assert_eq!(
                        result.unwrap_err().code(),
                        ErrorCode::OperatorNotAllowed,
                        "{sql_type:?} {op:?}"
                    );
                }
            }
        }
    }

    fn sample_value(sql_type: SqlType, op: FilterOp) -> Option<Value> {
        match op {
            FilterOp::IsNull | FilterOp::NotNull | FilterOp::IsTrue | FilterOp::IsFalse => None,
            FilterOp::In => match sql_type {
                SqlType::Numeric => Some(json!(["1", "2"])),
                _ => Some(json!(["a", "b"])),
            },
            _ => match sql_type {
                SqlType::Numeric => Some(json!("1.5")),
                SqlType::Boolean => Some(json!(true)),
                _ => Some(json!("a")),
            },
        }
    }

    fn sql_snippet(sql_type: SqlType, op: FilterOp) -> &'static str {
        match (sql_type, op) {
            (SqlType::Text, FilterOp::Eq) => "\"title\" = $1",
            (SqlType::Text, FilterOp::Neq) => "\"title\" IS DISTINCT FROM $1",
            (SqlType::Text, FilterOp::Gt) => "\"title\" > $1",
            (SqlType::Text, FilterOp::Gte) => "\"title\" >= $1",
            (SqlType::Text, FilterOp::Lt) => "\"title\" < $1",
            (SqlType::Text, FilterOp::Lte) => "\"title\" <= $1",
            (SqlType::Text, FilterOp::In) => "\"title\" = ANY($1::text[])",
            (SqlType::Text, FilterOp::Contains) => "\"title\" ILIKE '%' || $1 || '%' ESCAPE '\\'",
            (SqlType::Text, FilterOp::StartsWith) => "\"title\" LIKE $1 || '%' ESCAPE '\\'",
            (SqlType::Text, FilterOp::IsNull) => "\"title\" IS NULL",
            (SqlType::Text, FilterOp::NotNull) => "\"title\" IS NOT NULL",
            (SqlType::Numeric, FilterOp::Eq) => "\"amount\" = $1::numeric",
            (SqlType::Numeric, FilterOp::Neq) => "\"amount\" IS DISTINCT FROM $1::numeric",
            (SqlType::Numeric, FilterOp::Gt) => "\"amount\" > $1::numeric",
            (SqlType::Numeric, FilterOp::Gte) => "\"amount\" >= $1::numeric",
            (SqlType::Numeric, FilterOp::Lt) => "\"amount\" < $1::numeric",
            (SqlType::Numeric, FilterOp::Lte) => "\"amount\" <= $1::numeric",
            (SqlType::Numeric, FilterOp::In) => "\"amount\" = ANY($1::numeric[])",
            (SqlType::Numeric, FilterOp::IsNull) => "\"amount\" IS NULL",
            (SqlType::Numeric, FilterOp::NotNull) => "\"amount\" IS NOT NULL",
            (SqlType::Boolean, FilterOp::IsTrue) => "\"open\" IS TRUE",
            (SqlType::Boolean, FilterOp::IsFalse) => "\"open\" IS FALSE",
            (SqlType::Boolean, FilterOp::IsNull) => "\"open\" IS NULL",
            (SqlType::Boolean, FilterOp::NotNull) => "\"open\" IS NOT NULL",
            (SqlType::Jsonb, FilterOp::IsNull) => "(\"meta\" IS NULL OR \"meta\" = 'null'::jsonb)",
            (SqlType::Jsonb, FilterOp::NotNull) => {
                "(\"meta\" IS NOT NULL AND \"meta\" IS DISTINCT FROM 'null'::jsonb)"
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn rejects_invalid_request() {
        let view = deals();
        let err = build_rows_query(
            &view,
            &req_filter("nope", FilterOp::Eq, Some(json!("x"))),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnknownColumn);
        let mut many = RowsRequest {
            filters: (0..11)
                .map(|_| filt("title", FilterOp::IsNull, None))
                .collect(),
            ..RowsRequest::default()
        };
        assert_eq!(
            build_rows_query(&view, &many, None).unwrap_err().code(),
            ErrorCode::TooManyFilters
        );
        many.filters.pop();
        assert!(build_rows_query(&view, &many, None).is_ok());
        let mut bad_and_many = RowsRequest {
            filters: (0..11)
                .map(|i| filt(&format!("nope{i}"), FilterOp::Eq, Some(json!("x"))))
                .collect(),
            sort: Some(Sort {
                column: "missing".into(),
                dir: Dir::Asc,
            }),
            ..RowsRequest::default()
        };
        assert_eq!(
            build_rows_query(&view, &bad_and_many, None)
                .unwrap_err()
                .code(),
            ErrorCode::TooManyFilters
        );
        bad_and_many.limit = 7;
        assert_eq!(
            build_rows_query(&view, &bad_and_many, None)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidRequest
        );
        let long = "a".repeat(MAX_VALUE_BYTES + 1);
        assert_eq!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::Eq, Some(json!(long))),
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::ValueTooLong
        );
        let edge = "é".repeat(512);
        assert_eq!(edge.len(), MAX_VALUE_BYTES);
        assert!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::Eq, Some(json!(edge))),
                None
            )
            .is_ok()
        );
        assert_eq!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::Eq, Some(Value::String("é".repeat(513)))),
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::ValueTooLong
        );
        let items: Vec<_> = (0..101).map(|i| json!(i.to_string())).collect();
        assert_eq!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::In, Some(Value::Array(items))),
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::ValueTooLong
        );
        let hundred: Vec<_> = (0..100).map(|i| json!(format!("n{i}"))).collect();
        assert!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::In, Some(Value::Array(hundred))),
                None
            )
            .is_ok()
        );
        for bad in ["", "1.", ".5", "+1", "1e", "abc", " 1", "--1", "1.2.3"] {
            assert_eq!(
                build_rows_query(
                    &view,
                    &req_filter("amount", FilterOp::Eq, Some(json!(bad))),
                    None
                )
                .unwrap_err()
                .code(),
                ErrorCode::InvalidRequest,
                "{bad}"
            );
        }
        for good in ["0", "-1.5", "1e10", "1E-3", "9007199254740993", "00"] {
            assert!(
                build_rows_query(
                    &view,
                    &req_filter("amount", FilterOp::Eq, Some(json!(good))),
                    None
                )
                .is_ok(),
                "{good}"
            );
        }
        let from_number = ok(&view, &req_filter("amount", FilterOp::Eq, Some(json!(12))));
        assert_eq!(from_number.params[0], Param::Numeric("12".into()));
        assert_eq!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::Eq, Some(json!(1))),
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::IsNull, Some(json!("x"))),
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            build_rows_query(&view, &req_filter("title", FilterOp::Eq, None), None)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            build_rows_query(
                &view,
                &req_filter("title", FilterOp::In, Some(json!([]))),
                None
            )
            .unwrap_err()
            .code(),
            ErrorCode::InvalidRequest
        );
        for limit in [0_u16, 49, 75, 101, 501, 1000] {
            let req = RowsRequest {
                limit,
                ..RowsRequest::default()
            };
            assert_eq!(
                build_rows_query(&view, &req, None).unwrap_err().code(),
                ErrorCode::InvalidRequest
            );
        }
        for (limit, plus) in [(50_u16, 51), (100, 101), (250, 251), (500, 501)] {
            let req = RowsRequest {
                limit,
                ..RowsRequest::default()
            };
            let built = ok(&view, &req);
            assert!(
                built.sql.contains(&format!("LIMIT {plus}")),
                "limit {limit}: {}",
                built.sql
            );
            assert!(built.params.is_empty(), "{:?}", built.params);
            assert!(!built.sql.contains("LIMIT $"));
        }
        let mut sort = RowsRequest {
            sort: Some(Sort {
                column: "meta".into(),
                dir: Dir::Asc,
            }),
            ..RowsRequest::default()
        };
        assert_eq!(
            build_rows_query(&view, &sort, None).unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
        sort.sort = Some(Sort {
            column: "missing".into(),
            dir: Dir::Asc,
        });
        assert_eq!(
            build_rows_query(&view, &sort, None).unwrap_err().code(),
            ErrorCode::UnknownColumn
        );
        let mut cols = RowsRequest {
            columns: Some(vec![]),
            ..RowsRequest::default()
        };
        assert_eq!(
            build_rows_query(&view, &cols, None).unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
        cols.columns = Some(vec!["title".into(), "title".into()]);
        assert_eq!(
            build_rows_query(&view, &cols, None).unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
        cols.columns = Some(vec!["nope".into()]);
        assert_eq!(
            build_rows_query(&view, &cols, None).unwrap_err().code(),
            ErrorCode::UnknownColumn
        );
        cols.columns = Some(vec!["_doc".into()]);
        let built = ok(&view, &cols);
        assert_eq!(built.columns, vec!["_doc"]);
        assert!(built.raw_id);
        assert!(built.sql.contains("octet_length(page.\"_doc\"::text)"));
        assert!(!built.sql.contains("pg_column_size"));
        assert!(built.sql.contains("AS \"__id\""));
    }

    #[test]
    fn like_escapes_and_eq_does_not() {
        let view = deals();
        let raw = "100%_a\\b";
        let built = ok(
            &view,
            &req_filter("title", FilterOp::Contains, Some(json!(raw))),
        );
        assert_eq!(built.params[0], Param::Text("100\\%\\_a\\\\b".into()));
        assert!(built.sql.contains("ILIKE '%' || $1 || '%' ESCAPE '\\'"));
        assert!(!built.sql.contains(raw));
        let built = ok(
            &view,
            &req_filter("title", FilterOp::StartsWith, Some(json!("a_b%"))),
        );
        assert_eq!(built.params[0], Param::Text("a\\_b\\%".into()));
        assert!(built.sql.contains("LIKE $1 || '%' ESCAPE '\\'"));
        assert!(!built.sql.contains("ILIKE"));
        let built = ok(
            &view,
            &req_filter("title", FilterOp::Eq, Some(json!("100%"))),
        );
        assert_eq!(built.params[0], Param::Text("100%".into()));
        for (input, escaped) in [("%", "\\%"), ("_", "\\_"), ("\\", "\\\\")] {
            let built = ok(
                &view,
                &req_filter("title", FilterOp::Contains, Some(json!(input))),
            );
            assert_eq!(built.params[0], Param::Text(escaped.into()));
        }
    }

    #[test]
    fn injection_does_not_reach_sql() {
        let view = deals();
        let evil_col = "a\"; DROP TABLE documents; --";
        let err = build_rows_query(
            &view,
            &req_filter(evil_col, FilterOp::Eq, Some(json!("x"))),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnknownColumn);
        let payload = "zz'; DROP TABLE documents; --\0";
        let built = ok(
            &view,
            &req_filter("title", FilterOp::Eq, Some(json!(payload))),
        );
        assert!(!built.sql.contains(payload));
        assert!(!built.sql.contains("DROP TABLE"));
        assert_eq!(built.params[0], Param::Text(payload.into()));
        let mut with_tenant = req_filter("title", FilterOp::Eq, Some(json!("ok")));
        with_tenant.tenant_id = Some(payload.into());
        let built = ok(&view, &with_tenant);
        assert!(!built.sql.contains("DROP TABLE"));
        assert!(built.sql.contains("\"tenantId\" = $1 AND \"title\" = $2"));
        assert_eq!(built.params[0], Param::Text(payload.into()));
        assert_eq!(built.params[1], Param::Text("ok".into()));

        let mut docs = deals();
        docs.table = "legacy".into();
        docs.view = "_documents".into();
        docs.columns.insert(
            0,
            ColumnInfo::new(
                "table",
                SqlType::Text,
                VKind::System,
                None,
                false,
                true,
                false,
            ),
        );
        docs.implicit_table = Some(payload.into());
        let built = ok(&docs, &RowsRequest::default());
        assert!(built.sql.contains("\"table\" = $1"));
        assert!(!built.sql.contains("DROP TABLE"));
        assert_eq!(built.params[0], Param::Text(payload.into()));
    }

    #[test]
    fn keyset_in_both_directions() {
        let view = deals();
        let asc = RowsRequest {
            sort: Some(Sort {
                column: "amount".into(),
                dir: Dir::Asc,
            }),
            ..RowsRequest::default()
        };
        let cursor = cursor_for(&view, &asc, Some(CursorKey::Text("10.5".into())), "s01");
        let built = build_rows_query(&view, &asc, Some(&cursor)).unwrap();
        assert!(built.sql.contains(
            "(\"amount\" > $1::numeric OR (\"amount\" = $1::numeric AND \"id\" > $2) OR \"amount\" IS NULL)"
        ));
        assert!(
            built
                .sql
                .contains("ORDER BY \"amount\" ASC NULLS LAST, \"id\" ASC")
        );
        assert_eq!(
            built.params,
            vec![Param::Numeric("10.5".into()), Param::Text("s01".into())]
        );
        assert!(built.sql.contains("LIMIT 101"));
        assert!(built.sql.contains("page.\"amount\"::text AS \"amount\""));
        // `amount` is numeric and projected: the cell is already `::text`, so `__sort` is not needed.
        assert!(!built.raw_sort);
        assert!(!built.sql.contains("\"__sort\""));

        let desc = RowsRequest {
            sort: Some(Sort {
                column: "title".into(),
                dir: Dir::Desc,
            }),
            columns: Some(vec!["amount".into()]),
            ..RowsRequest::default()
        };
        let cursor = cursor_for(&view, &desc, Some(CursorKey::Text("m".into())), "s02");
        let built = build_rows_query(&view, &desc, Some(&cursor)).unwrap();
        assert!(
            built
                .sql
                .contains("(\"title\" < $1 OR (\"title\" = $1 AND \"id\" < $2))")
        );
        assert!(!built.sql.contains("\"title\" IS NOT NULL"));
        assert!(
            built
                .sql
                .contains("ORDER BY \"title\" DESC NULLS FIRST, \"id\" DESC")
        );
        assert!(built.raw_sort && built.raw_id);
        assert!(built.sql.contains("left(page.\"title\", 8193) AS \"__sort\""));
        assert!(built.sql.contains("octet_length(page.\"title\") AS \"__sort_bytes\""));
        assert!(built.sql.contains("page.\"amount\"::text AS \"amount\""));

        let cursor = cursor_for(&view, &desc, None, "s03");
        let built = build_rows_query(&view, &desc, Some(&cursor)).unwrap();
        assert!(
            built
                .sql
                .contains("((\"title\" IS NULL AND \"id\" < $1) OR \"title\" IS NOT NULL)")
        );
        assert_eq!(built.params[0], Param::Text("s03".into()));

        let asc_title = RowsRequest {
            sort: Some(Sort {
                column: "title".into(),
                dir: Dir::Asc,
            }),
            ..RowsRequest::default()
        };
        let cursor = cursor_for(&view, &asc_title, None, "s04");
        let built = build_rows_query(&view, &asc_title, Some(&cursor)).unwrap();
        assert!(built.sql.contains("(\"title\" IS NULL AND \"id\" > $1)"));
        // The page text may arrive truncated. `__sort` carries up to 8193 bytes and the real length.
        assert!(built.raw_sort);
        assert!(built.sql.contains("left(page.\"title\", 8193) AS \"__sort\""));
        assert!(built.sql.contains("octet_length(page.\"title\") AS \"__sort_bytes\""));

        let cursor = cursor_for(
            &view,
            &RowsRequest::default(),
            Some(CursorKey::Text("s05".into())),
            "s05",
        );
        let built = build_rows_query(&view, &RowsRequest::default(), Some(&cursor)).unwrap();
        assert!(built.sql.contains("WHERE \"id\" > $1"));
        assert!(built.sql.contains("ORDER BY \"id\" ASC"));
        assert!(!built.sql.contains("NULLS"));
        assert_eq!(built.params[0], Param::Text("s05".into()));

        let desc_id = RowsRequest {
            sort: Some(Sort {
                column: "id".into(),
                dir: Dir::Desc,
            }),
            ..RowsRequest::default()
        };
        let cursor = cursor_for(&view, &desc_id, Some(CursorKey::Text("s06".into())), "s06");
        let built = build_rows_query(&view, &desc_id, Some(&cursor)).unwrap();
        assert!(built.sql.contains("WHERE \"id\" < $1"));
        assert!(built.sql.contains("ORDER BY \"id\" DESC"));

        let by_open = RowsRequest {
            sort: Some(Sort {
                column: "open".into(),
                dir: Dir::Asc,
            }),
            ..RowsRequest::default()
        };
        let cursor = cursor_for(&view, &by_open, Some(CursorKey::Bool(false)), "s07");
        let built = build_rows_query(&view, &by_open, Some(&cursor)).unwrap();
        assert!(
            built
                .sql
                .contains("(\"open\" > $1 OR (\"open\" = $1 AND \"id\" > $2) OR \"open\" IS NULL)")
        );
        assert_eq!(built.params[0], Param::Bool(false));
        // Projected boolean: it is not truncated and does not carry `__sort`.
        assert!(!built.raw_sort);
        assert!(!built.sql.contains("\"__sort\""));

        let amount_fuera = RowsRequest {
            sort: Some(Sort {
                column: "amount".into(),
                dir: Dir::Desc,
            }),
            columns: Some(vec!["title".into()]),
            ..RowsRequest::default()
        };
        let built = ok(&view, &amount_fuera);
        assert!(built.raw_sort);
        assert!(built.sql.contains("page.\"amount\"::text AS \"__sort\""));
        assert!(!built.sql.contains("\"__sort_bytes\""));
        assert!(!built.sql.contains("left(page.\"amount\""));

        let wrong = Cursor {
            table: "other".into(),
            ..cursor
        };
        assert_eq!(
            build_rows_query(&view, &by_open, Some(&wrong))
                .unwrap_err()
                .code(),
            ErrorCode::CursorMismatch
        );
    }

    fn cursor_for(view: &ViewMeta, req: &RowsRequest, key: Option<CursorKey>, id: &str) -> Cursor {
        let (sort_column, dir) = match &req.sort {
            Some(sort) => (sort.column.clone(), sort.dir),
            None => ("id".into(), Dir::Asc),
        };
        Cursor {
            table: view.table.clone(),
            sort_column,
            dir,
            filters_hash: filters_hash(&req.filters, req.tenant_id.as_deref()),
            key,
            id: id.into(),
        }
    }

    #[test]
    fn cursor_round_trip_and_mismatches() {
        let view = deals();
        let req = RowsRequest {
            filters: vec![filt("title", FilterOp::Eq, Some(json!("open")))],
            sort: Some(Sort {
                column: "amount".into(),
                dir: Dir::Desc,
            }),
            tenant_id: Some("acme".into()),
            ..RowsRequest::default()
        };
        assert_eq!(
            canonical_scope(&req.filters, req.tenant_id.as_deref()),
            r#"{"filters":[{"column":"title","op":"eq","value":"open"}],"tenantId":"acme"}"#
        );
        assert_eq!(
            canonical_scope(&[], None),
            r#"{"filters":[],"tenantId":null}"#
        );
        assert_ne!(
            filters_hash(&req.filters, None),
            filters_hash(&req.filters, Some("acme"))
        );
        let swapped = vec![
            filt("title", FilterOp::Eq, Some(json!("open"))),
            filt("amount", FilterOp::Gt, Some(json!(1))),
        ];
        let reversed = vec![swapped[1].clone(), swapped[0].clone()];
        assert_ne!(filters_hash(&swapped, None), filters_hash(&reversed, None));
        assert_ne!(
            filters_hash(&[filt("amount", FilterOp::Eq, Some(json!(10)))], None),
            filters_hash(&[filt("amount", FilterOp::Eq, Some(json!("10")))], None)
        );

        let cursor = cursor_for(
            &view,
            &req,
            Some(CursorKey::Text("9007199254740993".into())),
            "s01h",
        );
        let raw = encode_cursor(&cursor).unwrap();
        let bytes = URL_SAFE_NO_PAD.decode(&raw).unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(
            text.starts_with(r#"{"v":1,"t":"deals","s":["amount","desc"],"f":"#),
            "{text}"
        );
        assert!(text.contains(r#""k":"9007199254740993""#), "{text}");
        assert!(text.contains(r#""id":"s01h""#), "{text}");
        assert!(!text.contains("sig"));
        let back = decode_cursor(&raw, &view, &req).unwrap();
        assert_eq!(back, cursor);
        assert_eq!(back.key, Some(CursorKey::Text("9007199254740993".into())));

        let bool_cursor = cursor_for(
            &view,
            &RowsRequest {
                sort: Some(Sort {
                    column: "open".into(),
                    dir: Dir::Asc,
                }),
                ..RowsRequest::default()
            },
            Some(CursorKey::Bool(true)),
            "s1",
        );
        let raw_bool = encode_cursor(&bool_cursor).unwrap();
        let bool_req = RowsRequest {
            sort: Some(Sort {
                column: "open".into(),
                dir: Dir::Asc,
            }),
            ..RowsRequest::default()
        };
        assert_eq!(
            decode_cursor(&raw_bool, &view, &bool_req).unwrap().key,
            Some(CursorKey::Bool(true))
        );

        let null_req = RowsRequest {
            sort: Some(Sort {
                column: "title".into(),
                dir: Dir::Desc,
            }),
            ..RowsRequest::default()
        };
        let null_cursor = cursor_for(&view, &null_req, None, "s2");
        let raw_null = encode_cursor(&null_cursor).unwrap();
        assert!(
            String::from_utf8(URL_SAFE_NO_PAD.decode(&raw_null).unwrap())
                .unwrap()
                .contains(r#""k":null"#)
        );
        assert_eq!(
            decode_cursor(&raw_null, &view, &null_req).unwrap().key,
            None
        );

        let mut other = req.clone();
        other.tenant_id = Some("beta".into());
        assert_eq!(
            decode_cursor(&raw, &view, &other).unwrap_err().code(),
            ErrorCode::CursorMismatch
        );
        other = req.clone();
        other.filters[0].value = Some(json!("closed"));
        assert_eq!(
            decode_cursor(&raw, &view, &other).unwrap_err().code(),
            ErrorCode::CursorMismatch
        );
        other = req.clone();
        other.sort = Some(Sort {
            column: "amount".into(),
            dir: Dir::Asc,
        });
        assert_eq!(
            decode_cursor(&raw, &view, &other).unwrap_err().code(),
            ErrorCode::CursorMismatch
        );
        other.sort = Some(Sort {
            column: "title".into(),
            dir: Dir::Desc,
        });
        assert_eq!(
            decode_cursor(&raw, &view, &other).unwrap_err().code(),
            ErrorCode::CursorMismatch
        );
        let mut other_view = view.clone();
        other_view.table = "tasks".into();
        assert_eq!(
            decode_cursor(&raw, &other_view, &req).unwrap_err().code(),
            ErrorCode::CursorMismatch
        );

        assert_eq!(
            decode_cursor("", &view, &req).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );
        assert_eq!(
            decode_cursor("@@@", &view, &req).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );
        assert_eq!(
            decode_cursor(&"a".repeat(MAX_CURSOR_BYTES + 1), &view, &req)
                .unwrap_err()
                .code(),
            ErrorCode::CursorInvalid
        );
        let padded = format!("{raw}{}", "a".repeat(MAX_CURSOR_BYTES));
        assert!(padded.len() > MAX_CURSOR_BYTES);
        assert_eq!(
            decode_cursor(&padded, &view, &req).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );
        let garbage = URL_SAFE_NO_PAD.encode(b"{\"v\":2}");
        assert_eq!(
            decode_cursor(&garbage, &view, &req).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );
        let extra = URL_SAFE_NO_PAD.encode(br#"{"v":1,"t":"deals","s":["amount","desc"],"f":"0123456789abcdef","k":"1","id":"s","sig":"x"}"#);
        assert_eq!(
            decode_cursor(&extra, &view, &req).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );
        let number_k = URL_SAFE_NO_PAD.encode(br#"{"v":1,"t":"deals","s":["amount","desc"],"f":"0123456789abcdef","k":9007199254740993,"id":"s"}"#);
        // The shape is valid but the hash does not match: mismatch wins before re-typing.
        assert_eq!(
            decode_cursor(&number_k, &view, &req).unwrap_err().code(),
            ErrorCode::CursorMismatch
        );
        // Force the real hash and a numeric k so the type check fails.
        let hash = filters_hash(&req.filters, req.tenant_id.as_deref());
        let forged = serde_json::json!({
            "v": 1,
            "t": "deals",
            "s": ["amount", "desc"],
            "f": hash,
            "k": 9007199254740993_u64,
            "id": "s01h"
        });
        let forged_raw = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        assert_eq!(
            decode_cursor(&forged_raw, &view, &req).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );

        let huge = Cursor {
            key: Some(CursorKey::Text("x".repeat(MAX_CURSOR_BYTES))),
            ..cursor
        };
        assert_eq!(
            encode_cursor(&huge).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );
    }

    #[test]
    fn cursor_id_must_match() {
        let view = deals();
        let req = RowsRequest::default();
        let bad = cursor_for(
            &view,
            &req,
            Some(CursorKey::Text("other".into())),
            "s05",
        );
        assert_eq!(
            build_rows_query(&view, &req, Some(&bad))
                .unwrap_err()
                .code(),
            ErrorCode::CursorInvalid
        );
        let raw = encode_cursor(&bad).unwrap();
        assert_eq!(
            decode_cursor(&raw, &view, &req).unwrap_err().code(),
            ErrorCode::CursorInvalid
        );
        assert_eq!(
            next_cursor(&view, &req, Some(CursorKey::Text("other".into())), "s05")
                .unwrap_err()
                .code(),
            ErrorCode::CursorInvalid
        );
        let good = next_cursor(&view, &req, Some(CursorKey::Text("s05".into())), "s05").unwrap();
        assert_eq!(
            decode_cursor(&good, &view, &req).unwrap().id,
            "s05"
        );
    }

    #[test]
    fn long_sort_value_is_not_cursor_invalid() {
        let view = deals();
        let req = RowsRequest {
            sort: Some(Sort {
                column: "title".into(),
                dir: Dir::Asc,
            }),
            ..RowsRequest::default()
        };
        let edge = "x".repeat(MAX_SORT_VALUE_BYTES);
        let raw = next_cursor(&view, &req, Some(CursorKey::Text(edge.clone())), "s-edge").unwrap();
        assert!(raw.len() <= MAX_CURSOR_BYTES, "{}", raw.len());
        assert!(raw.len() > 2 * 1024, "{}", raw.len());
        let back = decode_cursor(&raw, &view, &req).unwrap();
        assert_eq!(back.key, Some(CursorKey::Text(edge)));
        assert_eq!(back.id, "s-edge");

        // Each byte is escaped in JSON (`\"`) and then grows under base64url. It has to fit.
        let quotes = "\"".repeat(MAX_SORT_VALUE_BYTES);
        let escaped = next_cursor(
            &view,
            &req,
            Some(CursorKey::Text(quotes.clone())),
            "s-quote",
        )
        .unwrap();
        assert!(escaped.len() <= MAX_CURSOR_BYTES, "{}", escaped.len());
        assert_eq!(
            decode_cursor(&escaped, &view, &req).unwrap().key,
            Some(CursorKey::Text(quotes))
        );

        let too_long = "x".repeat(MAX_SORT_VALUE_BYTES + 1);
        let err = next_cursor(&view, &req, Some(CursorKey::Text(too_long)), "s-long").unwrap_err();
        assert_eq!(err.code(), ErrorCode::SortValueTooLong);
        assert_eq!(err.status(), 422);
        assert_ne!(err.code(), ErrorCode::CursorInvalid);
    }

    #[test]
    fn undeclared_table_requires_implicit_table() {
        let tables: std::collections::BTreeMap<String, crate::registry::TableSchema> =
            std::collections::BTreeMap::new();
        let (views, _) = crate::sqlread::plan_views("public", "vitral_read", &tables);
        let def = views.into_iter().next().unwrap();
        assert_eq!(def.name, "_documents");
        let declared = view_meta_from_def("legacy", "vitral_read", &def);
        assert!(declared.declared);
        assert!(declared.implicit_table.is_none());
        let undeclared = view_meta_undeclared("legacy", "vitral_read", &def, "legacy");
        assert!(!undeclared.declared);
        assert_eq!(undeclared.implicit_table.as_deref(), Some("legacy"));
        assert!(
            !undeclared
                .columns
                .iter()
                .find(|col| col.name == "_doc")
                .unwrap()
                .hidden_by_default
        );
        let built = ok(&undeclared, &RowsRequest::default());
        assert!(built.sql.contains("\"table\" = $1"));
        assert_eq!(built.params[0], Param::Text("legacy".into()));
        assert!(built.sql.contains("LIMIT 101"));
        assert!(!built.sql.contains("pg_column_size"));
        assert!(built.sql.contains("octet_length(page.\"_doc\"::text)"));
    }

    #[test]
    fn exact_count_with_cap() {
        let view = deals();
        let exact = CountRequest {
            filters: vec![],
            tenant_id: None,
            mode: CountMode::Exact,
        };
        match build_count_query(&view, &exact).unwrap() {
            CountPlan::Exact(built) => {
                assert_eq!(
                    built.sql,
                    "SELECT count(*) FROM (SELECT 1 FROM \"vitral_read\".\"deals\" LIMIT 100001) AS s"
                );
                assert!(built.params.is_empty());
            }
            CountPlan::Estimate | CountPlan::NoEstimate => panic!("expected exact"),
        }
        let filtered = CountRequest {
            filters: vec![filt("title", FilterOp::Eq, Some(json!("x")))],
            tenant_id: Some("acme".into()),
            mode: CountMode::Exact,
        };
        match build_count_query(&view, &filtered).unwrap() {
            CountPlan::Exact(built) => {
                assert!(
                    built
                        .sql
                        .contains("WHERE \"tenantId\" = $1 AND \"title\" = $2")
                );
                assert!(built.sql.contains("LIMIT 100001"));
                assert!(!built.sql.contains("LIMIT 100000"));
                assert_eq!(built.params[1], Param::Text("x".into()));
            }
            CountPlan::Estimate | CountPlan::NoEstimate => panic!("expected exact"),
        }
        let estimate = CountRequest {
            mode: CountMode::Estimate,
            ..filtered
        };
        assert!(matches!(
            build_count_query(&view, &estimate).unwrap(),
            CountPlan::NoEstimate
        ));
        let only_tenant = CountRequest {
            filters: vec![],
            tenant_id: Some("acme".into()),
            mode: CountMode::Estimate,
        };
        assert!(!catalog_estimate_applies(&only_tenant));
        assert!(matches!(
            build_count_query(&view, &only_tenant).unwrap(),
            CountPlan::NoEstimate
        ));
        let bare = CountRequest {
            filters: vec![],
            tenant_id: None,
            mode: CountMode::Estimate,
        };
        assert!(catalog_estimate_applies(&bare));
        assert!(matches!(
            build_count_query(&view, &bare).unwrap(),
            CountPlan::Estimate
        ));
        let bad = CountRequest {
            filters: vec![filt("nope", FilterOp::Eq, Some(json!("x")))],
            tenant_id: None,
            mode: CountMode::Estimate,
        };
        assert_eq!(
            build_count_query(&view, &bad).unwrap_err().code(),
            ErrorCode::UnknownColumn
        );
        assert_eq!(EXACT_COUNT_SCAN_LIMIT, 100_001);
    }

    #[test]
    fn error_codes_and_status() {
        let cases = [
            (ErrorCode::InvalidRequest, 400, "invalid_request"),
            (ErrorCode::UnknownTable, 404, "unknown_table"),
            (ErrorCode::UnknownColumn, 400, "unknown_column"),
            (ErrorCode::OperatorNotAllowed, 400, "operator_not_allowed"),
            (ErrorCode::TooManyFilters, 400, "too_many_filters"),
            (ErrorCode::ValueTooLong, 400, "value_too_long"),
            (ErrorCode::SortValueTooLong, 422, "sort_value_too_long"),
            (ErrorCode::CursorInvalid, 400, "cursor_invalid"),
            (ErrorCode::CursorMismatch, 400, "cursor_mismatch"),
            (ErrorCode::QueryTimeout, 504, "query_timeout"),
            (ErrorCode::Busy, 429, "busy"),
            (ErrorCode::RowNotFound, 404, "row_not_found"),
            (ErrorCode::RowTooLarge, 413, "row_too_large"),
            (ErrorCode::NotEnabled, 404, "not_enabled"),
            (ErrorCode::Unauthorized, 401, "unauthorized"),
            (ErrorCode::Forbidden, 403, "forbidden"),
            (ErrorCode::SchemaViolation, 400, "schema_violation"),
            (ErrorCode::ImmutableField, 400, "immutable_field"),
            (ErrorCode::TooManyOps, 400, "too_many_ops"),
            (ErrorCode::ReadOnlyKey, 403, "read_only_key"),
            (ErrorCode::WritesDisabled, 403, "writes_disabled"),
            (ErrorCode::ProtectedTable, 403, "protected_table"),
            (ErrorCode::VersionConflict, 409, "version_conflict"),
            (ErrorCode::AlreadyExists, 409, "already_exists"),
            (ErrorCode::ConflictRetry, 409, "conflict_retry"),
            (ErrorCode::CommitPending, 500, "commit_pending"),
        ];
        for (code, status, name) in cases {
            assert_eq!(code.http_status(), status);
            assert_eq!(code.as_str(), name);
            assert_eq!(serde_json::to_value(code).unwrap(), json!(name));
            assert_eq!(ApiError::new(code, "x").status(), status);
        }
        let busy = ApiError::new(ErrorCode::Busy, "the server is busy").retry_after(1);
        assert_eq!(
            serde_json::to_value(&busy).unwrap(),
            json!({"error": {"code": "busy", "message": "the server is busy", "retryAfter": 1}})
        );
        let response = error_response(&busy);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers().get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()),
            Some("1")
        );
        let other = error_response(&ApiError::new(ErrorCode::UnknownTable, "x"));
        assert!(other.headers().get(header::RETRY_AFTER).is_none());
    }

    #[test]
    fn log_escapes_controls_and_truncates() {
        assert_eq!(log_field("deals"), "deals");
        assert_eq!(log_field("deals\ninjected"), "deals_injected");
        assert_eq!(log_field("a\r\nb"), "a__b");
        assert_eq!(log_field("col\u{0000}umn"), "col_umn");
        assert_eq!(log_field(&"x".repeat(200)).chars().count(), 80);
        assert_eq!(log_field(""), "-");
        assert_eq!(strip_controls("sort=a\nb/asc"), "sort=a_b/asc");
    }

    /// The variables come from a table, not from the environment: other tests read it meanwhile.
    #[cfg(debug_assertions)]
    #[test]
    fn timing_hooks_are_read_in_debug() {
        let hooks = |statement: &str, sleep: &str| {
            TestHooks::from_lookup(&|name| match name {
                "VITRAL_DATA_BROWSER_STATEMENT_MS" => Some(statement.to_string()),
                "VITRAL_DATA_BROWSER_TEST_SLEEP_MS" => Some(sleep.to_string()),
                _ => None,
            })
        };
        let set = hooks("200", "1500");
        assert_eq!(set.statement_ms(5_000), 200);
        assert_eq!(set.sleep_secs(), Some(1.5));
        for (statement, sleep) in [("0", "no"), ("60001", "0")] {
            let invalid = hooks(statement, sleep);
            assert_eq!(invalid.statement_ms(5_000), 5_000);
            assert_eq!(invalid.sleep_secs(), None);
        }
        let unset = TestHooks::from_lookup(&|_| None);
        assert_eq!(unset, TestHooks::default());
        assert_eq!(unset.statement_ms(5_000), 5_000);
        assert_eq!(unset.sleep_secs(), None);
        assert_eq!(unset.insert_id(), None);
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn timing_hooks_are_ignored_in_release() {
        let hooks = TestHooks {
            statement_ms: Some(200),
            sleep_ms: Some(1500),
            insert_id: Some("x".into()),
        };
        assert_eq!(hooks.statement_ms(5_000), 5_000);
        assert_eq!(hooks.sleep_secs(), None);
        assert_eq!(hooks.insert_id(), None);
    }

    #[test]
    fn request_rejects_unknown_fields() {
        assert!(
            serde_json::from_str::<RowsRequest>(r#"{"limit":100,"filters":[],"extra":1}"#).is_err()
        );
        assert!(
            serde_json::from_str::<Filter>(r#"{"column":"a","op":"eq","value":"b","nope":1}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<CountRequest>(r#"{"mode":"exact","filters":[],"x":1}"#).is_err()
        );
        let bare: RowsRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(bare.limit, 100);
        assert!(bare.filters.is_empty());
        assert!(serde_json::from_str::<RowsRequest>(r#"{"limit":"100"}"#).is_err());
        assert!(serde_json::from_str::<Sort>(r#"{"column":"id","dir":"ASC"}"#).is_err());
    }

    #[test]
    fn contract_fixtures() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/data-browser/contract/fixtures");
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".json") {
                files.push((name, std::fs::read_to_string(entry.path()).unwrap()));
            }
        }
        files.sort();
        assert!(files.len() >= 6, "{files:?}");
        for (name, text) in &files {
            match name.as_str() {
                "rows-request-default.json" => {
                    let req: RowsRequest = serde_json::from_str(text).unwrap();
                    assert_eq!(req.limit, 100);
                    assert!(req.filters.is_empty());
                    assert!(req.sort.is_none() && req.cursor.is_none() && req.tenant_id.is_none());
                }
                "rows-request-filtered.json" => {
                    let req: RowsRequest = serde_json::from_str(text).unwrap();
                    assert_eq!(req.filters.len(), 6);
                    assert_eq!(req.sort.as_ref().unwrap().dir, Dir::Desc);
                    assert_eq!(req.tenant_id.as_deref(), Some("acme"));
                    assert_eq!(req.limit, 50);
                    assert_eq!(
                        req.columns.as_deref().map(|cols| cols.iter().map(String::as_str).collect::<Vec<_>>()),
                        Some(vec!["id", "title", "amount"])
                    );
                    assert!(matches!(req.filters[2].value, Some(Value::Number(_))));
                    assert!(req.filters[5].value.is_none());
                    let cursor = decode_cursor(
                        req.cursor.as_deref().unwrap(),
                        &fixture_view(),
                        &req,
                    )
                    .unwrap_or_else(|err| panic!("{err}"));
                    assert_eq!(cursor.sort_column, "amount");
                    assert_eq!(cursor.dir, Dir::Desc);
                    assert_eq!(cursor.id, "s01ARZ3NDEKTSV4RRFFQ69G5FAV");
                    assert_eq!(cursor.key, Some(CursorKey::Text("10.5".into())));
                    assert_eq!(encode_cursor(&cursor).unwrap(), req.cursor.unwrap());
                }
                "count-request.json" => {
                    let req: CountRequest = serde_json::from_str(text).unwrap();
                    assert_eq!(req.mode, CountMode::Exact);
                    assert_eq!(req.tenant_id.as_deref(), Some("acme"));
                }
                "rows-response.json" => assert_round_trip::<RowsResponse>(text),
                "count-response.json" => {
                    assert_round_trip::<CountResponse>(text);
                    let count: CountResponse = serde_json::from_str(text).unwrap();
                    assert_eq!(count.value, Some(EXACT_COUNT_CAP));
                    assert!(count.exact && count.capped);
                }
                "mask-email.json" => {
                    // The mask is tested by `auth_admin` (parity with `partialEmail`).
                    let value: Value = serde_json::from_str(text).unwrap();
                    assert!(value["cases"].as_array().is_some_and(|cases| !cases.is_empty()));
                }
                "rows-response-redacted.json" => {
                    assert_round_trip::<RowsResponse>(text);
                    let rows: RowsResponse = serde_json::from_str(text).unwrap();
                    let masked = rows.rows[0].cells.iter().find(|cell| matches!(cell, Cell::Masked { .. })).unwrap();
                    assert_eq!(
                        masked,
                        &Cell::Masked { kind: MaskKind::Email, preview: Some("a\u{2022}\u{2022}\u{2022}@e\u{2022}\u{2022}\u{2022}.com".into()) }
                    );
                    assert_eq!(rows.columns, crate::auth_redacted::table_infos()[0].columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>());
                }
                "tables-response-redacted.json" => {
                    assert_round_trip::<TablesResponse>(text);
                    let tables: TablesResponse = serde_json::from_str(text).unwrap();
                    // Catalog for an `auth:admin` key: only the two tables, as the engine builds them.
                    assert_eq!(tables.tables, crate::auth_redacted::table_infos());
                }
                "tables-response.json" => {
                    assert_round_trip::<TablesResponse>(text);
                    let tables: TablesResponse = serde_json::from_str(text).unwrap();
                    assert_eq!(tables.tables.len(), 3);
                    assert!(
                        !tables.tables[0]
                            .columns
                            .iter()
                            .any(|col| col.name == "id" && !col.sortable)
                    );
                    let doc = tables.tables[0]
                        .columns
                        .iter()
                        .find(|col| col.name == "_doc")
                        .unwrap();
                    assert!(doc.hidden_by_default && !doc.sortable);
                    let owner = tables.tables[0]
                        .columns
                        .iter()
                        .find(|col| col.name == "ownerId")
                        .unwrap();
                    assert_eq!(owner.ref_table.as_deref(), Some("users"));
                    assert_eq!(owner.kind, VKind::Id);
                    assert!(tables.tables[1].strict.is_none());
                    assert!(
                        !tables.tables[1]
                            .columns
                            .iter()
                            .find(|col| col.name == "_doc")
                            .unwrap()
                            .hidden_by_default
                    );
                    assert_eq!(tables.tables[0].access, crate::databrowse_write::TableAccess::Normal);
                    assert_eq!(tables.tables[1].access, crate::databrowse_write::TableAccess::Normal);
                    assert_eq!(tables.tables[2].name, "members");
                    assert!(!tables.tables[2].declared);
                    assert!(tables.tables[2].strict.is_none());
                    assert_eq!(tables.tables[2].access, crate::databrowse_write::TableAccess::ReadOnly);
                    // The fixture is the default catalog (switch off), not the process environment.
                    assert_eq!(
                        tables.capabilities,
                        EngineCapabilities {
                            writes: false,
                            write_ops: Vec::new(),
                            version: true,
                        }
                    );
                    let mut sin_caps = serde_json::to_value(&tables).unwrap();
                    sin_caps.as_object_mut().unwrap().remove("capabilities");
                    assert!(serde_json::from_value::<TablesResponse>(sin_caps).is_err());
                }
                "error.json" => {
                    assert_round_trip::<ApiError>(text);
                    let err: ApiError = serde_json::from_str(text).unwrap();
                    assert_eq!(err.code(), ErrorCode::UnknownColumn);
                    assert_eq!(err.status(), 400);
                }
                "row-response.json" => {
                    assert_round_trip::<RowResponse>(text);
                    let row: RowResponse = serde_json::from_str(text).unwrap();
                    assert_eq!(row.version, 7);
                    assert!(
                        serde_json::from_str::<RowResponse>(
                            r#"{"id":"a","tenantId":"t","values":{},"bytes":0}"#
                        )
                        .is_err()
                    );
                }
                "writes-request.json" => {
                    assert_round_trip::<crate::databrowse_write::WriteRequest>(text);
                    let body: crate::databrowse_write::WriteRequest = serde_json::from_str(text).unwrap();
                    let target = crate::databrowse_write::WriteTarget {
                        name: "deals".into(),
                        declared: true,
                        has_vector_index: false,
                        access: crate::databrowse_write::TableAccess::Normal,
                    };
                    crate::databrowse_write::validate_write(&target, &body, text.len()).unwrap();
                }
                "writes-response.json" => assert_round_trip::<crate::databrowse_write::WriteResponse>(text),
                "writes-error-schema-violation.json" => {
                    assert_error_fixture(text, crate::databrowse_write::schema_violation("tenantId"));
                }
                "writes-error-immutable-field.json" => {
                    assert_error_fixture(text, crate::databrowse_write::immutable_field("id"));
                }
                "writes-error-too-many-ops.json" => {
                    assert_error_fixture(text, crate::databrowse_write::too_many_ops());
                }
                "writes-error-read-only-key.json" => {
                    assert_error_fixture(text, crate::databrowse_write::read_only_key());
                }
                "writes-error-writes-disabled.json" => {
                    assert_error_fixture(text, crate::databrowse_write::writes_disabled());
                }
                "writes-error-protected-table.json" => {
                    assert_error_fixture(text, crate::databrowse_write::protected_table());
                }
                "writes-error-version-conflict.json" => {
                    assert_error_fixture(text, crate::databrowse_write::version_conflict(0, 9));
                }
                "writes-error-already-exists.json" => {
                    assert_error_fixture(text, crate::databrowse_write::already_exists());
                }
                "writes-error-conflict-retry.json" => {
                    assert_error_fixture(text, crate::databrowse_write::conflict_retry());
                }
                other => panic!("fixture without a type: {other}"),
            }
        }
    }

    /// Columns of the `rows-request-filtered.json` request, used to decode its cursor.
    fn fixture_view() -> ViewMeta {
        ViewMeta {
            table: "deals".into(),
            schema: "vitral_read".into(),
            view: "deals".into(),
            declared: true,
            implicit_table: None,
            columns: vec![
                ColumnInfo::new("id", SqlType::Text, VKind::System, None, false, true, false),
                ColumnInfo::new(
                    "tenantId",
                    SqlType::Text,
                    VKind::System,
                    None,
                    false,
                    true,
                    false,
                ),
                ColumnInfo::new("title", SqlType::Text, VKind::String, None, false, false, false),
                ColumnInfo::new(
                    "status",
                    SqlType::Text,
                    VKind::String,
                    None,
                    false,
                    false,
                    false,
                ),
                ColumnInfo::new("tag", SqlType::Text, VKind::String, None, false, false, false),
                ColumnInfo::new(
                    "deletedAt",
                    SqlType::Text,
                    VKind::String,
                    None,
                    true,
                    false,
                    false,
                ),
                ColumnInfo::new(
                    "amount",
                    SqlType::Numeric,
                    VKind::Number,
                    None,
                    false,
                    false,
                    false,
                ),
            ],
        }
    }

    fn assert_round_trip<T: DeserializeOwned + Serialize>(text: &str) {
        let original: Value = serde_json::from_str(text).unwrap();
        let typed: T =
            serde_json::from_value(original.clone()).unwrap_or_else(|err| panic!("{err}\n{text}"));
        let back = serde_json::to_value(&typed).unwrap();
        assert_eq!(original, back);
    }

    fn assert_error_fixture(text: &str, expected: ApiError) {
        assert_round_trip::<ApiError>(text);
        let err: ApiError = serde_json::from_str(text).unwrap();
        assert_eq!(err, expected);
        assert_eq!(err.status(), expected.status());
    }

    fn row_view_for_version(declared: bool, implicit: Option<&str>, table: &str) -> ViewMeta {
        let mut columns = vec![
            ColumnInfo::new("id", SqlType::Text, VKind::System, None, false, true, false),
            ColumnInfo::new("tenantId", SqlType::Text, VKind::System, None, false, true, false),
            ColumnInfo::new("_doc", SqlType::Jsonb, VKind::System, None, false, true, true),
        ];
        if implicit.is_some() || !declared {
            columns.push(ColumnInfo::new(
                "table",
                SqlType::Text,
                VKind::System,
                None,
                false,
                true,
                false,
            ));
        }
        ViewMeta {
            table: table.into(),
            schema: "vitral_read".into(),
            view: if declared { table.into() } else { "_documents".into() },
            declared,
            implicit_table: implicit.map(str::to_string),
            columns,
        }
    }

    #[test]
    fn row_reads_version_in_same_statement() {
        let declared = row_view_for_version(true, None, "deals");
        let built = row_sql(&declared, "vitral", "s01").unwrap();
        assert_eq!(built.sql.matches("SELECT").count(), 1, "{}", built.sql);
        assert!(built.sql.contains("k.version"), "{}", built.sql);
        assert!(built.sql.contains("vitral_browser_keys"), "{}", built.sql);
        assert!(!is_named_documents_table(&built.sql), "{}", built.sql);
        assert!(!built.sql.contains(';'), "{}", built.sql);
        assert!(built.sql.contains("k.table_name = $1"), "{}", built.sql);
        assert!(built.sql.contains("v.\"id\" = $2"), "{}", built.sql);
        assert_eq!(
            built.params,
            vec![Param::Text("deals".into()), Param::Text("s01".into())]
        );

        let implicit = row_view_for_version(false, Some("notes"), "notes");
        let built = row_sql(&implicit, "engine", "n1").unwrap();
        assert!(built.sql.contains("v.\"table\" = $1"), "{}", built.sql);
        assert!(built.sql.contains("k.table_name = $1"), "{}", built.sql);
        assert!(!built.sql.contains("$3"), "{}", built.sql);
        assert_eq!(built.params.len(), 2);
        assert!(!is_named_documents_table(&built.sql), "{}", built.sql);

        let all = row_view_for_version(false, None, "_documents");
        let built = row_sql(&all, "vitral", "s01").unwrap();
        assert!(built.sql.contains("k.table_name = v.\"table\""), "{}", built.sql);
        assert!(!built.sql.contains("k.table_name = $"), "{}", built.sql);
        assert!(built.sql.contains(&exclude_hidden_sql("v.\"table\"")), "{}", built.sql);
        assert!(built.sql.contains(&exclude_hidden_sql("k.table_name")), "{}", built.sql);
        assert_eq!(built.params, vec![Param::Text("s01".into())]);
        assert_eq!(built.sql.matches("SELECT").count(), 1, "{}", built.sql);
        assert!(!is_named_documents_table(&built.sql), "{}", built.sql);
        let declared_sql = row_sql(&declared, "vitral", "s01").unwrap();
        assert!(!declared_sql.sql.contains("starts_with"), "{}", declared_sql.sql);
        let implicit_sql = row_sql(&implicit, "engine", "n1").unwrap();
        assert!(!implicit_sql.sql.contains("starts_with"), "{}", implicit_sql.sql);

        let evil = row_sql(&declared, "vitral", "a' OR 1=1").unwrap();
        assert!(!evil.sql.contains("OR 1=1"), "{}", evil.sql);
        assert_eq!(evil.params.last(), Some(&Param::Text("a' OR 1=1".into())));
        assert!(row_sql(&declared, "vitral", "a\0b").is_err());
    }

    /// `_documents` is the view. The `documents` table must not appear in the role's SQL.
    fn is_named_documents_table(sql: &str) -> bool {
        sql.to_lowercase()
            .split("_documents")
            .any(|part| part.contains("documents"))
    }

    #[test]
    fn catalog_omits_hidden_and_announces_capabilities() {
        let def = ViewDef {
            name: "x".into(),
            sql: String::new(),
            columns: Vec::new(),
        };
        let empty = Registry::default();
        assert!(info_from("_authSessions", false, None, &def, Vec::new(), None, &empty).is_none());
        assert!(info_from("auth_sessions", false, None, &def, Vec::new(), None, &empty).is_none());
        let members = info_from("members", false, None, &def, Vec::new(), Some(1), &empty).unwrap();
        assert_eq!(members.access, crate::databrowse_write::TableAccess::ReadOnly);
        let documents = info_from("_documents", false, None, &def, Vec::new(), Some(9), &empty).unwrap();
        assert_eq!(documents.access, crate::databrowse_write::TableAccess::ReadOnly);
        let deals = info_from("deals", true, Some(true), &def, Vec::new(), Some(3), &empty).unwrap();
        assert_eq!(deals.access, crate::databrowse_write::TableAccess::Normal);
        let prefix = crate::databrowse_write::HIDDEN_TABLE_PREFIX;
        let long_hidden = format!("{prefix}{}", "x".repeat(60));
        let kept = omit_hidden_skipped(vec![
            "_authSessions: the name exceeds 63 bytes".into(),
            format!("{long_hidden}: the name exceeds 63 bytes"),
            "_authSessions.long_field: the name exceeds 63 bytes".into(),
            "deals.a_long_field: the name exceeds 63 bytes".into(),
            "deals._authfoo: the name exceeds 63 bytes".into(),
            "_documents: the name is the view that holds every table".into(),
            "_AuthSessions: the name exceeds 63 bytes".into(),
            "auth_sessions: reserved name of the _auth area".into(),
            "auth_sessions.field: the name exceeds 63 bytes".into(),
            "notes.auth_sessions: the name exceeds 63 bytes".into(),
        ]);
        assert_eq!(
            kept,
            vec![
                "deals.a_long_field: the name exceeds 63 bytes".to_string(),
                "deals._authfoo: the name exceeds 63 bytes".to_string(),
                "_documents: the name is the view that holds every table".to_string(),
                "_AuthSessions: the name exceeds 63 bytes".to_string(),
                "notes.auth_sessions: the name exceeds 63 bytes".to_string(),
            ]
        );
        let on = engine_capabilities(true);
        assert!(on.version && on.writes);
        assert_eq!(on.write_ops, crate::databrowse_write::WRITE_OP_KINDS.to_vec());
        let off = engine_capabilities(false);
        assert!(off.version && !off.writes);
        assert!(off.write_ops.is_empty());
    }

    #[test]
    fn catalog_flags_access_table_as_read_only() {
        let def = ViewDef {
            name: "x".into(),
            sql: String::new(),
            columns: Vec::new(),
        };
        let mut registry = Registry::default();
        registry.insert(
            "who".into(),
            crate::registry::Func {
                kind: crate::registry::Kind::Query,
                args: Default::default(),
                returns: None,
                internal: false,
                http: false,
                access: Some(crate::access::Access::Member(crate::access::MemberOpts {
                    table: Some("team".into()),
                    user_field: Some("uid".into()),
                    role: Some(vec!["admin".into()]),
                })),
                tier: crate::registry::Tier::Strict,
            },
        );
        let team = info_from("team", true, Some(false), &def, Vec::new(), None, &registry).unwrap();
        assert_eq!(team.access, crate::databrowse_write::TableAccess::ReadOnly);
        let look = info_from("Team", true, Some(false), &def, Vec::new(), None, &registry).unwrap();
        assert_eq!(look.access, crate::databrowse_write::TableAccess::Normal);
        let deals = info_from("deals", true, Some(true), &def, Vec::new(), Some(3), &registry).unwrap();
        assert_eq!(deals.access, crate::databrowse_write::TableAccess::Normal);
        let members = info_from("members", false, None, &def, Vec::new(), Some(1), &registry).unwrap();
        assert_eq!(members.access, crate::databrowse_write::TableAccess::ReadOnly);
    }

    #[test]
    fn documents_excludes_hidden_tables() {
        let pred_table = exclude_hidden_sql("\"table\"");
        let pred_k = exclude_hidden_sql("k.table_name");
        assert_eq!(
            pred_table,
            "NOT starts_with(\"table\", '_auth') AND \"table\" <> 'auth_sessions' AND \"table\" <> 'auth_refresh_tokens' AND \"table\" <> 'auth_passwords' AND \"table\" <> 'auth_verified_emails' AND \"table\" <> 'auth_challenges' AND \"table\" <> 'auth_signing_keys' AND \"table\" <> 'auth_rate_limits' AND \"table\" <> 'auth_audit' AND \"table\" <> 'auth_issuer' AND \"table\" <> 'auth_users' AND \"table\" <> 'auth_accounts' AND \"table\" <> 'auth_oauth_requests' AND \"table\" <> 'auth_totp' AND \"table\" <> 'auth_backup_codes' AND \"table\" <> 'auth_mfa_challenges' AND \"table\" <> 'auth_passkeys' AND \"table\" <> 'auth_passkey_challenges'"
        );

        let all = row_view_for_version(false, None, "_documents");
        assert!(!id_index_page(&all, &RowsRequest::default()).unwrap());
        let page = ok(&all, &RowsRequest::default());
        assert!(page.sql.contains(&pred_table), "{}", page.sql);
        assert!(page.params.is_empty(), "{:?}", page.params);
        assert!(!is_named_documents_table(&page.sql), "{}", page.sql);

        let filtered = ok(&all, &req_filter("table", FilterOp::Eq, Some(json!("_authSessions"))));
        assert!(filtered.sql.contains(&pred_table), "{}", filtered.sql);
        assert!(filtered.sql.contains("\"table\" = $1"), "{}", filtered.sql);
        assert_eq!(filtered.params, vec![Param::Text("_authSessions".into())]);

        let exact = CountRequest {
            filters: vec![],
            tenant_id: None,
            mode: CountMode::Exact,
        };
        match build_count_query(&all, &exact).unwrap() {
            CountPlan::Exact(built) => {
                assert!(built.sql.contains(&pred_table), "{}", built.sql);
                assert!(built.params.is_empty(), "{:?}", built.params);
            }
            CountPlan::Estimate | CountPlan::NoEstimate => panic!("expected exact"),
        }
        let filtered_count = CountRequest {
            filters: vec![filt("table", FilterOp::Eq, Some(json!("_authSessions")))],
            tenant_id: None,
            mode: CountMode::Exact,
        };
        match build_count_query(&all, &filtered_count).unwrap() {
            CountPlan::Exact(built) => {
                assert!(built.sql.contains(&pred_table), "{}", built.sql);
                assert!(built.sql.contains("\"table\" = $1"), "{}", built.sql);
                assert_eq!(built.params, vec![Param::Text("_authSessions".into())]);
            }
            CountPlan::Estimate | CountPlan::NoEstimate => panic!("expected exact"),
        }

        let keys = id_keyset_sql("vitral", "_documents", None, None, Dir::Asc, 50).unwrap();
        assert!(keys.sql.contains(&pred_k), "{}", keys.sql);
        assert!(!keys.sql.contains("k.table_name ="), "{}", keys.sql);
        assert!(keys.params.is_empty(), "{:?}", keys.params);
        assert!(!is_named_documents_table(&keys.sql), "{}", keys.sql);

        let deals_keys = id_keyset_sql("vitral", "deals", None, None, Dir::Asc, 50).unwrap();
        assert!(!deals_keys.sql.contains("starts_with"), "{}", deals_keys.sql);
        assert!(deals_keys.sql.contains("k.table_name = $1"), "{}", deals_keys.sql);

        let fetch = build_ids_fetch(&all, &RowsRequest::default(), &["s01".into()]).unwrap();
        assert!(fetch.sql.contains(&pred_table), "{}", fetch.sql);

        let declared = deals();
        assert!(!ok(&declared, &RowsRequest::default()).sql.contains("starts_with"));
        let implicit = row_view_for_version(false, Some("notes"), "notes");
        assert!(!ok(&implicit, &RowsRequest::default()).sql.contains("starts_with"));
        let implicit_fetch = build_ids_fetch(&implicit, &RowsRequest::default(), &["n1".into()]).unwrap();
        assert!(!implicit_fetch.sql.contains("starts_with"), "{}", implicit_fetch.sql);
    }

    #[test]
    fn id_page_does_not_name_documents() {
        let query = id_keyset_sql("vitral", "deals", Some("acme"), Some("s01"), Dir::Desc, 50).unwrap();
        let sql = query.sql.to_lowercase();
        assert!(!sql.contains("documents"), "{}", query.sql);
        assert!(query.sql.contains("vitral_browser_keys"), "{}", query.sql);
        assert!(query.sql.contains("LIMIT 51"), "{}", query.sql);
        assert!(query.sql.contains("ORDER BY k.id DESC"), "{}", query.sql);
        assert!(!query.sql.contains("IS NULL"), "{}", query.sql);
        assert_eq!(query.params.len(), 3);
    }

    #[test]
    fn mcv_estimate_and_values_outside_list() {
        let stats = TableStats {
            reltuples: 1000.0,
            n_distinct: Some(4.0),
            mcv: vec![("deals".into(), 0.5), ("notes".into(), 0.25)],
        };
        assert_eq!(estimate_rows("deals", &stats), Some(500));
        assert_eq!(estimate_rows("notes", &stats), Some(250));
        // 2 values remain at frequency 0.25: 125 each.
        assert_eq!(estimate_rows("tasks", &stats), Some(125));
        assert_eq!(estimate_all(&stats), Some(1000));
        let unknown = TableStats {
            reltuples: -1.0,
            n_distinct: None,
            mcv: Vec::new(),
        };
        assert_eq!(estimate_rows("deals", &unknown), None);
        assert_eq!(estimate_all(&unknown), None);
    }
}
