//! Direct writes, with no HTTP route and without going through a scene function.
//!
//! The HTTP route defines the wire contract. These types are internal and deliberately different:
//! the route translates into them. A batch is all or nothing: one transaction, one commit, and if one op fails nothing is left.

use serde_json::{Map, Value};
use sqlx::{Postgres, Transaction};

use crate::db::{self, OpErr, Session};
use crate::mutate::{self, DirectFut, DirectWork};
use crate::subscribe::Engine;

/// One op of the batch. It is not the route's JSON: the route builds this from its wire contract.
#[derive(Debug, Clone)]
pub enum DirectOp {
    Insert {
        document: Value,
    },
    /// `set` merges top-level fields, like `ctx.db.patch`. `unset` removes optional fields.
    Patch {
        id: String,
        expected_version: Option<i64>,
        set: Map<String, Value>,
        unset: Vec<String>,
    },
    Replace {
        id: String,
        expected_version: Option<i64>,
        document: Value,
    },
    Delete {
        id: String,
        expected_version: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpResult {
    pub id: String,
    /// The resulting version. For a delete, the version the row had (it does not increase).
    pub version: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOut {
    pub results: Vec<OpResult>,
    /// The `num` that subscriptions see.
    pub commit: i64,
    /// First `admin_audit` row in request order. `None` if nothing was audited.
    pub audit_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteErr {
    VersionConflict {
        op_index: usize,
        current_version: i64,
    },
    ImmutableField {
        op_index: usize,
        field: &'static str,
    },
    Schema {
        op_index: usize,
        message: String,
    },
    Rejected {
        op_index: usize,
        message: String,
    },
    /// A hidden table, an authorization table (`members` or another one in the registry) or a redacted one.
    /// `_documents` is [`WriteErr::Rejected`], unless a function names it for authorization.
    Protected,
    /// The id already exists (a `23505` race, or the row appeared under the lock).
    AlreadyExists,
    /// `statement_timeout` or `lock_timeout` inside the batch.
    Timeout,
    /// The `vak_` was revoked before the batch committed.
    Revoked,
    /// Eight serialization conflicts. Nothing from the batch was written.
    ConflictExhausted,
    /// The COMMIT already went through but the public number was not assigned. The rows may be there.
    SettleFailed {
        results: Vec<OpResult>,
        audit_id: Option<String>,
    },
    Internal(String),
}

/// Who is writing, for `admin_audit`. `fields` follows the order of `ops` and holds names only.
#[derive(Debug, Clone)]
pub struct AuditStamp {
    pub key_kind: String,
    pub key_id: Option<String>,
    pub key_name: Option<String>,
    pub actor: Option<String>,
    pub undo_of: Option<String>,
    pub fields: Vec<Vec<String>>,
}

/// Local cap for the write transaction. Not the same as the one for reads.
const WRITE_STATEMENT_TIMEOUT_MS: u64 = 5_000;
const WRITE_LOCK_TIMEOUT_MS: u64 = 1_000;

struct PreparedAudit {
    index: usize,
    id: String,
    action: &'static str,
    doc_id: String,
    tenant_id: Option<String>,
    version_before: Option<i64>,
    version_after: Option<i64>,
    fields: Vec<String>,
}

struct Batch<'a> {
    table: &'a str,
    ops: &'a [DirectOp],
    recheck_key: Option<String>,
    audit: Option<AuditStamp>,
    prepared: Vec<PreparedAudit>,
    audit_ids: Vec<String>,
}

impl DirectWork for Batch<'_> {
    type Out = Vec<OpResult>;
    type Err = WriteErr;

    fn apply<'a>(
        &'a mut self,
        tx: &'a mut Transaction<'_, Postgres>,
        session: &'a mut Session,
    ) -> DirectFut<'a, Result<Self::Out, Self::Err>> {
        Box::pin(async move {
            // A 40001 retries the same `Batch`. The previous transaction was already rolled back.
            self.prepared.clear();
            set_write_timeouts(tx).await?;
            if let Some(key_id) = &self.recheck_key {
                recheck_key(tx, key_id).await?;
            }
            if let Some(audit) = &self.audit
                && audit.fields.len() != self.ops.len()
            {
                return Err(WriteErr::Internal("incomplete audit".into()));
            }
            guard_table(session, self.table, self.ops)?;
            if self.audit.is_some() {
                self.audit_ids = (0..self.ops.len()).map(|_| new_audit_id()).collect();
            }
            // Locks are taken in id order. The index the client sees is the request order.
            let mut order: Vec<usize> = (0..self.ops.len()).collect();
            order.sort_by(|&left, &right| {
                op_id(&self.ops[left])
                    .cmp(op_id(&self.ops[right]))
                    .then(left.cmp(&right))
            });
            let mut indexed = Vec::with_capacity(order.len());
            for op_index in order {
                let op = self.ops[op_index].clone();
                let applied = apply_one(tx, session, self.table, &op)
                    .await
                    .map_err(|err| with_index(op_index, err))?;
                if self.audit.is_some() {
                    let fields = self
                        .audit
                        .as_ref()
                        .and_then(|stamp| stamp.fields.get(op_index).cloned())
                        .unwrap_or_default();
                    let audit_id = self
                        .audit_ids
                        .get(op_index)
                        .cloned()
                        .unwrap_or_else(new_audit_id);
                    self.prepared.push(prepare_audit(
                        session,
                        self.table,
                        op_index,
                        &op,
                        &applied,
                        audit_id,
                        fields,
                    ));
                }
                indexed.push((
                    op_index,
                    OpResult {
                        id: applied.id,
                        version: applied.version,
                    },
                ));
            }
            indexed.sort_by_key(|(index, _)| *index);
            Ok(indexed.into_iter().map(|(_, result)| result).collect())
        })
    }

    fn after<'a>(
        &'a mut self,
        tx: &'a mut Transaction<'_, Postgres>,
        _session: &'a Session,
        _value: &'a Self::Out,
    ) -> DirectFut<'a, Result<(), mutate::AfterErr>> {
        Box::pin(async move {
            if self.prepared.is_empty() {
                return Ok(());
            }
            let Some(audit) = self.audit.clone() else {
                return Err(mutate::AfterErr::Internal("incomplete audit".into()));
            };
            let commit_id: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM commits WHERE xid = pg_current_xact_id() ORDER BY id DESC LIMIT 1",
            )
            .fetch_optional(&mut **tx)
            .await
            .map_err(after_sql)?;
            let Some(commit_id) = commit_id else {
                return Err(mutate::AfterErr::Internal("no commit".into()));
            };
            self.prepared.sort_by_key(|row| row.index);
            for row in &self.prepared {
                sqlx::query(
                    "INSERT INTO admin_audit (\
                       id, key_kind, key_id, key_name, actor, action, table_name, doc_id, \
                       tenant_id, version_before, version_after, commit, fields, undo_of\
                     ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
                )
                .bind(&row.id)
                .bind(&audit.key_kind)
                .bind(&audit.key_id)
                .bind(&audit.key_name)
                .bind(&audit.actor)
                .bind(row.action)
                .bind(self.table)
                .bind(&row.doc_id)
                .bind(&row.tenant_id)
                .bind(row.version_before)
                .bind(row.version_after)
                .bind(commit_id)
                .bind(&row.fields)
                .bind(&audit.undo_of)
                .execute(&mut **tx)
                .await
                .map_err(after_sql)?;
            }
            Ok(())
        })
    }
}

fn with_index(op_index: usize, err: OpErr) -> WriteErr {
    match err {
        OpErr::VersionConflict { current } => WriteErr::VersionConflict {
            op_index,
            current_version: current,
        },
        OpErr::Immutable(field) => WriteErr::ImmutableField { op_index, field },
        OpErr::Schema(message) => WriteErr::Schema { op_index, message },
        OpErr::User(message) => WriteErr::Rejected { op_index, message },
        OpErr::AlreadyExists => WriteErr::AlreadyExists,
        OpErr::NotFound => WriteErr::Rejected {
            op_index,
            message: "does not exist".into(),
        },
        OpErr::Timeout => WriteErr::Timeout,
        // `op_of_sql` already set `session.force_retry` on a 40001. If it is not retried, there is no message.
        OpErr::Retry => WriteErr::Internal("retry".into()),
        OpErr::Internal(_) => WriteErr::Internal("database error".into()),
    }
}

async fn apply_one(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    op: &DirectOp,
) -> Result<db::Applied, OpErr> {
    match op {
        DirectOp::Insert { document } => {
            db::insert_in(tx, session, table, document.clone()).await
        }
        DirectOp::Patch {
            id,
            expected_version,
            set,
            unset,
        } => {
            db::patch_in(
                tx,
                session,
                table,
                id,
                Value::Object(set.clone()),
                None,
                unset,
                *expected_version,
            )
            .await
        }
        DirectOp::Replace {
            id,
            expected_version,
            document,
        } => db::replace_doc(tx, session, table, id, document.clone(), *expected_version).await,
        DirectOp::Delete {
            id,
            expected_version,
        } => db::delete_in(tx, session, table, id, None, *expected_version).await,
    }
}

fn from_direct(err: mutate::DirectErr<WriteErr>) -> WriteErr {
    match err {
        mutate::DirectErr::Apply(err) => err,
        mutate::DirectErr::ConflictExhausted { .. } => WriteErr::ConflictExhausted,
        // `after_sql` sets this text. It is not a Postgres message.
        mutate::DirectErr::Internal(message) if message == "query_timeout" => WriteErr::Timeout,
        mutate::DirectErr::Internal(_) => WriteErr::Internal("database error".into()),
    }
}

/// Applies `ops` to `table` in one transaction. No HTTP route and no audit.
///
/// `expected_version`, when present, is compared with `documents.version` under `FOR UPDATE`. If it
/// does not match, the whole batch is rolled back. The returned `commit` is the `num` that
/// subscriptions already see.
pub async fn apply_writes(
    engine: &Engine,
    table: &str,
    ops: &[DirectOp],
) -> Result<WriteOut, WriteErr> {
    run(engine, table, ops, None, None).await
}

/// The same batch, with the `vak_` recheck and the `admin_audit` row inside the transaction.
pub async fn apply_audited_writes(
    engine: &Engine,
    table: &str,
    ops: &[DirectOp],
    recheck_key: Option<&str>,
    audit: AuditStamp,
) -> Result<WriteOut, WriteErr> {
    run(engine, table, ops, recheck_key.map(str::to_string), Some(audit)).await
}

async fn run(
    engine: &Engine,
    table: &str,
    ops: &[DirectOp],
    recheck_key: Option<String>,
    audit: Option<AuditStamp>,
) -> Result<WriteOut, WriteErr> {
    if ops.is_empty() {
        return Err(WriteErr::Rejected {
            op_index: 0,
            message: "the batch has no operations".into(),
        });
    }
    let mut batch = Batch {
        table,
        ops,
        recheck_key,
        audit,
        prepared: Vec::new(),
        audit_ids: Vec::new(),
    };
    let registry = engine.registry_handle();
    let out = mutate::commit_direct(engine.pool(), &registry, engine.live_notify(), &mut batch)
        .await
        .map_err(from_direct)?;
    let audit_id = batch.audit_ids.first().cloned();
    let commit = match out.commit_id {
        Some(id) => match engine.live_notify().settle(engine.pool(), id).await {
            Ok(num) => num,
            Err(_) => {
                eprintln!("data browser: the commit was left without a number");
                return Err(WriteErr::SettleFailed {
                    results: out.value,
                    audit_id,
                });
            }
        },
        None => latest_num(engine).await?,
    };
    Ok(WriteOut {
        results: out.value,
        commit,
        audit_id,
    })
}

async fn set_write_timeouts(tx: &mut Transaction<'_, Postgres>) -> Result<(), WriteErr> {
    let statement = format!("SET LOCAL statement_timeout = '{WRITE_STATEMENT_TIMEOUT_MS}ms'");
    sqlx::query(&statement)
        .execute(&mut **tx)
        .await
        .map_err(sql_write)?;
    let lock = format!("SET LOCAL lock_timeout = '{WRITE_LOCK_TIMEOUT_MS}ms'");
    sqlx::query(&lock).execute(&mut **tx).await.map_err(sql_write)?;
    Ok(())
}

async fn recheck_key(tx: &mut Transaction<'_, Postgres>, key_id: &str) -> Result<(), WriteErr> {
    let live: Option<String> = sqlx::query_scalar(
        "SELECT id FROM admin_keys WHERE id = $1 AND revoked_at IS NULL FOR SHARE",
    )
    .bind(key_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(sql_write)?;
    if live.is_none() {
        Err(WriteErr::Revoked)
    } else {
        Ok(())
    }
}

fn guard_table(session: &Session, table: &str, ops: &[DirectOp]) -> Result<(), WriteErr> {
    use crate::databrowse_write::{TableAccess, table_policy, tenant_id_ok};
    // This transaction's registry, not a copy taken when entering the route:
    // a reload that changed the access tables is visible here.
    let registry = session
        .registry
        .lock()
        .map_err(|_| WriteErr::Internal("registry unavailable".into()))?;
    match table_policy(table, &registry) {
        TableAccess::Hidden | TableAccess::ReadOnly | TableAccess::Redacted => {
            return Err(WriteErr::Protected);
        }
        TableAccess::Normal => {}
    }
    // The catalog marks `_documents` as read_only. The response is still 400 with
    // the same text as [`crate::databrowse_write::validate_write`], not 403.
    // If a function names it for authorization, `table_policy` already returned ReadOnly.
    if table == crate::sqlread::ALL_VIEW {
        return Err(WriteErr::Rejected {
            op_index: 0,
            message: "cannot write to _documents".into(),
        });
    }
    let declared = registry.table(table).is_some();
    let vector = !registry.fields_for(table).1.is_empty();
    drop(registry);
    for (index, op) in ops.iter().enumerate() {
        match op {
            DirectOp::Delete { .. } => {}
            DirectOp::Insert { document } => {
                if !declared {
                    return Err(WriteErr::Rejected {
                        op_index: index,
                        message: "a table without a schema only allows delete".into(),
                    });
                }
                let tenant = document.get("tenantId").and_then(serde_json::Value::as_str).unwrap_or("");
                if !tenant_id_ok(tenant) {
                    return Err(WriteErr::Schema {
                        op_index: index,
                        message: "tenantId".into(),
                    });
                }
            }
            DirectOp::Patch { .. } => {
                if !declared {
                    return Err(WriteErr::Rejected {
                        op_index: index,
                        message: "a table without a schema only allows delete".into(),
                    });
                }
            }
            DirectOp::Replace { .. } => {
                if !declared {
                    return Err(WriteErr::Rejected {
                        op_index: index,
                        message: "a table without a schema only allows delete".into(),
                    });
                }
                if vector {
                    return Err(WriteErr::Rejected {
                        op_index: index,
                        message: "replace is not available on a table with a vector index".into(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn op_id(op: &DirectOp) -> &str {
    match op {
        DirectOp::Insert { document } => document.get("id").and_then(serde_json::Value::as_str).unwrap_or(""),
        DirectOp::Patch { id, .. } | DirectOp::Replace { id, .. } | DirectOp::Delete { id, .. } => id,
    }
}

fn new_audit_id() -> String {
    ulid::Ulid::new().to_string()
}

fn prepare_audit(
    session: &Session,
    table: &str,
    op_index: usize,
    op: &DirectOp,
    applied: &db::Applied,
    audit_id: String,
    fields: Vec<String>,
) -> PreparedAudit {
    let (action, version_before, version_after) = match op {
        DirectOp::Insert { .. } => ("insert", None, Some(applied.version)),
        DirectOp::Patch { .. } => ("patch", Some(applied.version - 1), Some(applied.version)),
        DirectOp::Replace { .. } => ("replace", Some(applied.version - 1), Some(applied.version)),
        DirectOp::Delete { .. } => ("delete", Some(applied.version), None),
    };
    let tenant_id = session
        .changes
        .iter()
        .rev()
        .find(|change| change.table == table && change.id == applied.id)
        .map(|change| change.tenant_id.clone());
    PreparedAudit {
        index: op_index,
        id: audit_id,
        action,
        doc_id: applied.id.clone(),
        tenant_id,
        version_before,
        version_after,
        fields,
    }
}

fn sql_write(err: sqlx::Error) -> WriteErr {
    if let Some(db_err) = err.as_database_error() {
        match db_err.code().as_deref() {
            Some("57014" | "55P03") => return WriteErr::Timeout,
            Some(state) => {
                eprintln!("data browser: sqlstate {state}");
                return WriteErr::Internal("database error".into());
            }
            None => {}
        }
    }
    eprintln!("data browser: database error");
    WriteErr::Internal("database error".into())
}

fn after_sql(err: sqlx::Error) -> mutate::AfterErr {
    if let Some(db_err) = err.as_database_error() {
        match db_err.code().as_deref() {
            Some("40001" | "40P01") => return mutate::AfterErr::Retry,
            Some("57014" | "55P03") => {
                return mutate::AfterErr::Internal("query_timeout".into());
            }
            Some(state) => {
                eprintln!("data browser: sqlstate {state}");
                return mutate::AfterErr::Internal("database error".into());
            }
            None => {}
        }
    }
    eprintln!("data browser: database error");
    mutate::AfterErr::Internal("database error".into())
}

async fn latest_num(engine: &Engine) -> Result<i64, WriteErr> {
    sqlx::query_scalar("SELECT coalesce(max(num), 0)::bigint FROM commits")
        .fetch_one(engine.pool())
        .await
        .map_err(|_| WriteErr::Internal("database error".into()))
}

/// The same path the import uses, for a test or a caller that brings its own work.
pub async fn commit_direct<W: DirectWork>(
    engine: &Engine,
    work: &mut W,
) -> Result<mutate::DirectOut<W::Out>, mutate::DirectErr<W::Err>> {
    let registry = engine.registry_handle();
    mutate::commit_direct(engine.pool(), &registry, engine.live_notify(), work).await
}

#[cfg(test)]
mod guard_tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::{DirectOp, WriteErr, guard_table};
    use crate::access::{Access, MemberOpts};
    use crate::db::{Mode, Session};
    use crate::registry::{Func, Kind, Registry};

    fn member_table(table: &str) -> Func {
        Func {
            kind: Kind::Query,
            args: Default::default(),
            returns: None,
            internal: false,
            http: false,
            access: Some(Access::Member(MemberOpts {
                table: Some(table.to_string()),
                user_field: Some("uid".into()),
                role: Some(vec!["admin".into()]),
            })),
            tier: crate::registry::Tier::Strict,
        }
    }

    #[test]
    fn guard_table_reads_transaction_registry() {
        let mut registry = Registry::default();
        registry.insert("who".into(), member_table("team"));
        let session = Session::new(Mode::Mutation, 0, Arc::new(Mutex::new(registry)));
        let ops = [
            DirectOp::Insert { document: json!({"tenantId": "victim", "uid": "iss|them", "role": "admin"}) },
            DirectOp::Patch {
                id: "row".into(),
                expected_version: Some(1),
                set: Default::default(),
                unset: Vec::new(),
            },
            DirectOp::Replace {
                id: "row".into(),
                expected_version: Some(1),
                document: json!({"uid": "iss|them", "role": "admin"}),
            },
            DirectOp::Delete { id: "row".into(), expected_version: None },
        ];
        for op in ops {
            assert!(
                matches!(guard_table(&session, "team", &[op]).unwrap_err(), WriteErr::Protected),
                "team"
            );
        }
        assert!(matches!(
            guard_table(&session, "members", &[DirectOp::Delete { id: "m".into(), expected_version: None }]).unwrap_err(),
            WriteErr::Protected
        ));
        // Different case means a different table. Without a schema, delete goes through and insert does not.
        assert!(guard_table(&session, "Team", &[DirectOp::Delete { id: "x".into(), expected_version: None }]).is_ok());
        match guard_table(
            &session,
            "Team",
            &[DirectOp::Insert { document: json!({"tenantId": "acme"}) }],
        )
        .unwrap_err()
        {
            WriteErr::Rejected { message, .. } => {
                assert_eq!(message, "a table without a schema only allows delete");
            }
            other => panic!("{other:?}"),
        }

        session.registry.lock().expect("registry").insert(
            "who".into(),
            Func {
                kind: Kind::Query,
                args: Default::default(),
                returns: None,
                internal: false,
                http: false,
                access: Some(Access::User),
                tier: crate::registry::Tier::Strict,
            },
        );
        assert!(guard_table(&session, "team", &[DirectOp::Delete { id: "x".into(), expected_version: None }]).is_ok());
        assert!(matches!(
            guard_table(&session, "members", &[DirectOp::Delete { id: "m".into(), expected_version: None }]).unwrap_err(),
            WriteErr::Protected
        ));
    }
}
