//! `POST /admin/external-write`: tell the engine that rows of a document table changed in a way
//! the capture did not see (a write made with the triggers disabled, a restore, a migration), so
//! live queries re-run and, if asked, the derived entries are rebuilt. Experimental; needs
//! `VITRAL_EXTERNAL_WRITES` on. See `docs/operations/external-writes.md`.
//!
//! The request becomes one `commits` row, written through [`crate::mutate::write_commit_as`]
//! (the locks and the numbering of any other commit) with an origin of its own:
//!
//! - `ids` (and a tenant): one row-level change per id. A hint does not know what a row was
//!   before, so the change lists the fields the row has now as trimmed values, which every read
//!   of that table and tenant that looks at one of them counts as touched. An id with no row
//!   (it was deleted) cannot be described like that and is announced as a coarse change to the
//!   (table, tenant).
//! - a tenant, no `ids`: a coarse change to the (table, tenant).
//! - tenant `*`: a table-wide change, which takes the exclusive scope lock and is delivered like
//!   the table-wide changes of raw writes (`extwide.rs`).
//!
//! With `rebuild` the origin is `ext-hint` and the reconciler (`extreconcile.rs`) handles the
//! commit like an `ext` one; without it the origin is `ext-notify` and nothing is rebuilt.

use std::collections::{BTreeSet, HashMap};

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::anno::{self, Change};
use crate::extwide::{ORIGIN_HINT, ORIGIN_NOTIFY};
use crate::mutate::StepErr;

/// Most ids in one request.
pub const MAX_IDS: usize = 1000;

/// Longest table name, tenant and id, in bytes.
const MAX_TABLE: usize = 128;
const MAX_TENANT: usize = 256;
const MAX_ID: usize = 256;

/// Attempts when the commit loses a deadlock to another writer.
const ATTEMPTS: u32 = 3;

pub const SHAPE: &str = "expected {\"table\": string, \"tenantId\"?: string, \"ids\"?: [string], \
                         \"rebuild\"?: boolean}";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Body {
    table: String,
    tenant_id: Option<String>,
    ids: Option<Vec<String>>,
    rebuild: Option<bool>,
}

/// How much of the table the request names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Rows,
    Tenant,
    Table,
}

impl Reach {
    pub fn as_str(self) -> &'static str {
        match self {
            Reach::Rows => "rows",
            Reach::Tenant => "tenant",
            Reach::Table => "table",
        }
    }
}

/// A checked request.
#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub table: String,
    /// A tenant, or `*` for every tenant of the table.
    pub tenant: String,
    /// Sorted and without repeats; empty unless the scope is [`Reach::Rows`].
    pub ids: Vec<String>,
    pub rebuild: bool,
}

impl Request {
    pub fn reach(&self) -> Reach {
        if !self.ids.is_empty() {
            Reach::Rows
        } else if self.tenant == anno::ALL_TENANTS {
            Reach::Table
        } else {
            Reach::Tenant
        }
    }

    fn origin(&self) -> &'static str {
        if self.rebuild { ORIGIN_HINT } else { ORIGIN_NOTIFY }
    }
}

fn text_ok(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

/// Checks a JSON body. The error is a message for the caller (400).
pub fn parse(bytes: &[u8]) -> Result<Request, String> {
    let body: Body = serde_json::from_slice(bytes).map_err(|_| SHAPE.to_string())?;
    // `*` as a table is the capture's marker for "every table" (a `TRUNCATE`): never a hint.
    if !text_ok(&body.table, MAX_TABLE) || body.table == anno::GLOBAL {
        return Err(format!(
            "table: a document table name of 1 to {MAX_TABLE} characters, without control characters"
        ));
    }
    if crate::auth_area::is_reserved_document_table(&body.table) {
        return Err(crate::auth_area::reserved_message(&body.table));
    }
    let tenant = body.tenant_id.unwrap_or_else(|| anno::ALL_TENANTS.to_string());
    if !text_ok(&tenant, MAX_TENANT) {
        return Err(format!(
            "tenantId: 1 to {MAX_TENANT} characters, or \"*\" for every tenant"
        ));
    }
    let mut ids = BTreeSet::new();
    if let Some(list) = body.ids {
        if list.is_empty() {
            return Err("ids: leave it out to name the whole tenant or table".into());
        }
        if list.len() > MAX_IDS {
            return Err(format!("ids: at most {MAX_IDS} per request"));
        }
        if tenant == anno::ALL_TENANTS {
            return Err("ids: name the tenant they belong to (tenantId is not \"*\")".into());
        }
        for id in list {
            if !text_ok(&id, MAX_ID) {
                return Err(format!(
                    "ids: each is 1 to {MAX_ID} characters, without control characters"
                ));
            }
            ids.insert(id);
        }
    }
    Ok(Request {
        table: body.table,
        tenant,
        ids: ids.into_iter().collect(),
        rebuild: body.rebuild.unwrap_or(true),
    })
}

/// What was written.
#[derive(Debug)]
pub struct Written {
    /// The `commits.id` (the sequencer gives it its number within about a second).
    pub commit: i64,
    pub reach: Reach,
}

/// Why nothing was written.
pub enum Failure {
    /// Lost a deadlock more than [`ATTEMPTS`] times.
    Busy,
    Internal(String),
}

fn coarse(table: &str, tenant: &str) -> Change {
    let marker = json!({"$unknown": true});
    Change {
        table: table.to_string(),
        id: "*".into(),
        tenant_id: tenant.to_string(),
        before: Some(marker.clone()),
        after: Some(marker),
    }
}

/// The row as a change can describe it when the old row is not known: `id` and `tenantId` as
/// they are, every other field as a trimmed value (which any read of that field counts as hit).
fn unknown_fields(id: &str, tenant: &str, data: &Value) -> Value {
    let mut doc = Map::new();
    if let Some(fields) = data.as_object() {
        for key in fields.keys() {
            doc.insert(key.clone(), json!({"$omitted": true}));
        }
    }
    doc.insert("id".into(), Value::String(id.to_string()));
    doc.insert("tenantId".into(), Value::String(tenant.to_string()));
    Value::Object(doc)
}

async fn changes_for(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    req: &Request,
) -> Result<Vec<Change>, String> {
    if req.reach() != Reach::Rows {
        return Ok(vec![coarse(&req.table, &req.tenant)]);
    }
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT id, data FROM documents \
         WHERE table_name = $1 AND tenant_id = $2 AND id = ANY($3)",
    )
    .bind(&req.table)
    .bind(&req.tenant)
    .bind(&req.ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    let found: HashMap<String, Value> = rows.into_iter().collect();
    let mut changes = Vec::new();
    let mut missing = false;
    for id in &req.ids {
        match found.get(id) {
            Some(data) => {
                let doc = unknown_fields(id, &req.tenant, data);
                changes.push(Change {
                    table: req.table.clone(),
                    id: id.clone(),
                    tenant_id: req.tenant.clone(),
                    before: Some(doc.clone()),
                    after: Some(doc),
                });
            }
            None => missing = true,
        }
    }
    if missing {
        changes.push(coarse(&req.table, &req.tenant));
    }
    Ok(changes)
}

/// Writes the commit and asks the sequencer to number it.
pub async fn announce(
    pool: &PgPool,
    kick: &crate::sequence::Kick,
    req: &Request,
) -> Result<Written, Failure> {
    let wide = req.reach() == Reach::Table;
    for _ in 0..ATTEMPTS {
        let mut tx = pool
            .begin()
            .await
            .map_err(|err| Failure::Internal(err.to_string()))?;
        let changes = changes_for(&mut tx, req).await.map_err(Failure::Internal)?;
        match crate::mutate::write_commit_as(&mut tx, &changes, req.origin(), wide).await {
            Ok(Some(commit)) => {
                tx.commit()
                    .await
                    .map_err(|err| Failure::Internal(err.to_string()))?;
                kick.sequence_soon();
                return Ok(Written { commit, reach: req.reach() });
            }
            Ok(None) => return Err(Failure::Internal("no change to write".into())),
            Err(StepErr::Internal(err)) => return Err(Failure::Internal(err)),
            // A deadlock or a serialization failure: the transaction rolls back with `tx`.
            Err(StepErr::Retry | StepErr::Conflict) => {}
        }
    }
    Err(Failure::Busy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(body: Value) -> Request {
        parse(body.to_string().as_bytes()).unwrap()
    }

    fn bad(body: Value) -> String {
        parse(body.to_string().as_bytes()).unwrap_err()
    }

    #[test]
    fn defaults_are_the_whole_table_with_a_rebuild() {
        let req = ok(json!({"table": "orders"}));
        assert_eq!(
            req,
            Request { table: "orders".into(), tenant: "*".into(), ids: vec![], rebuild: true }
        );
        assert_eq!(req.reach(), Reach::Table);
        assert_eq!(req.origin(), "ext-hint");
    }

    #[test]
    fn scope_follows_the_tenant_and_the_ids() {
        assert_eq!(ok(json!({"table": "t", "tenantId": "A"})).reach(), Reach::Tenant);
        let rows =
            ok(json!({"table": "t", "tenantId": "A", "ids": ["b", "a", "b"], "rebuild": false}));
        assert_eq!(rows.reach(), Reach::Rows);
        assert_eq!(rows.ids, ["a", "b"], "sorted, no repeats");
        assert_eq!(rows.origin(), "ext-notify");
    }

    #[test]
    fn refuses_what_is_not_a_request_for_a_document_table() {
        for body in [
            json!({}),
            json!({"table": ""}),
            json!({"table": "*"}),
            json!({"table": "a\u{0}b"}),
            json!({"table": "x".repeat(129)}),
            json!({"table": "_auth_users"}),
            json!({"table": "auth_sessions"}),
            json!({"table": 5}),
            json!({"table": "t", "tenantId": ""}),
            json!({"table": "t", "tenantId": 5}),
            json!({"table": "t", "tenantId": "x".repeat(257)}),
            json!({"table": "t", "rebuild": "yes"}),
            json!({"table": "t", "extra": 1}),
            json!({"table": "t", "ids": ["a"]}),
            json!({"table": "t", "tenantId": "*", "ids": ["a"]}),
            json!({"table": "t", "tenantId": "A", "ids": []}),
            json!({"table": "t", "tenantId": "A", "ids": [""]}),
            json!({"table": "t", "tenantId": "A", "ids": [1]}),
            json!({"table": "t", "tenantId": "A", "ids": ["x".repeat(257)]}),
        ] {
            assert!(!bad(body.clone()).is_empty(), "{body}");
        }
        assert!(parse(b"nope").is_err());
        assert!(parse(b"[]").is_err());
    }

    #[test]
    fn ids_are_bounded() {
        let many = |n: usize| (0..n).map(|i| format!("id{i}")).collect::<Vec<_>>();
        let body = |n| json!({"table": "t", "tenantId": "A", "ids": many(n)});
        assert!(parse(body(MAX_IDS).to_string().as_bytes()).is_ok());
        assert!(bad(body(MAX_IDS + 1)).contains("at most"));
    }

    #[test]
    fn a_row_with_unknown_history_lists_its_fields_as_trimmed() {
        let doc = unknown_fields("a", "T", &json!({"id": "a", "tenantId": "T", "kind": "x", "n": 1}));
        assert_eq!(
            doc,
            json!({"id": "a", "tenantId": "T", "kind": {"$omitted": true}, "n": {"$omitted": true}})
        );
    }
}
