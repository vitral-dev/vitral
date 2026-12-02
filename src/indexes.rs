//! Indexes declared by the scene (`index(table, name, fields)`).
//!
//! Each document has, per index, a binary key in `index_entries`: the field
//! values encoded so that byte order (Postgres `bytea` order) is the order
//! of the values, plus the id at the end so the key is unique. Rust and Postgres compare
//! the same way, so the range a query reads is exactly the range a write invalidates.

use std::cmp::Ordering;

use serde_json::{Map, Value};
use sqlx::{PgPool, Postgres, Transaction};

use crate::anno::Read;
use crate::db::{Session, map_sql};
use crate::isolate::Fail;
use crate::limits::LIST_CAP;

const TAG_MISSING: u8 = 0x00;
const TAG_NULL: u8 = 0x01;
const TAG_NUMBER: u8 = 0x02;
const TAG_STRING: u8 = 0x03;
const TAG_BOOL: u8 = 0x04;
const TAG_OTHER: u8 = 0x05;

const SCAN_BATCH: i64 = 256;
pub const MAX_PAGE: usize = 1000;
const MAX_FIELDS: usize = 16;

/// Sortable bytes for a value. Order: missing < null < number < string < boolean < array/object.
pub fn encode_value(value: Option<&Value>, out: &mut Vec<u8>) {
    match value {
        None => out.push(TAG_MISSING),
        Some(Value::Null) => out.push(TAG_NULL),
        Some(Value::Number(n)) => {
            out.push(TAG_NUMBER);
            let f = n.as_f64().unwrap_or(0.0);
            let f = if f == 0.0 { 0.0 } else { f }; // -0 == 0
            let bits = f.to_bits();
            let ordered = if bits >> 63 == 1 { !bits } else { bits | (1 << 63) };
            out.extend_from_slice(&ordered.to_be_bytes());
        }
        Some(Value::String(s)) => {
            out.push(TAG_STRING);
            escape(s.as_bytes(), out);
        }
        Some(Value::Bool(b)) => {
            out.push(TAG_BOOL);
            out.push(u8::from(*b));
        }
        Some(other) => {
            out.push(TAG_OTHER);
            let text = serde_json::to_string(&canonical(other)).unwrap_or_default();
            escape(text.as_bytes(), out);
        }
    }
}

/// 0x00 → 0x00 0xFF and a 0x00 0x00 terminator: no encoded string is a prefix of another.
fn escape(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.push(0);
    out.push(0);
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), canonical(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        Value::Number(n) => n
            .as_f64()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        other => other.clone(),
    }
}

/// Dotted field path: `"author.name"`.
pub fn field<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = doc;
    for part in path.split('.') {
        current = current.as_object()?.get(part)?;
    }
    Some(current)
}

pub fn doc_key(fields: &[String], doc: &Value, id: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for name in fields {
        encode_value(field(doc, name), &mut out);
    }
    encode_value(Some(&Value::String(id.to_string())), &mut out);
    out
}

/// The smallest byte string greater than every string that starts with `prefix`. `None` = unbounded.
pub fn successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.pop() {
        if last < 0xFF {
            out.push(last + 1);
            return Some(out);
        }
    }
    None
}

pub fn compare(a: Option<&Value>, b: Option<&Value>) -> Ordering {
    let mut left = Vec::new();
    let mut right = Vec::new();
    encode_value(a, &mut left);
    encode_value(b, &mut right);
    left.cmp(&right)
}

/// `[lo, hi)` over full keys.
#[derive(Debug, Clone, PartialEq)]
pub struct Range {
    pub lo: Vec<u8>,
    pub hi: Option<Vec<u8>>,
}

impl Range {
    pub fn contains(&self, key: &[u8]) -> bool {
        key >= self.lo.as_slice() && self.hi.as_deref().is_none_or(|hi| key < hi)
    }
}

/// What `withIndex` sends: equalities on a prefix of the fields and at most one range on the next field.
pub fn bounds(fields: &[String], spec: &Value) -> Result<Range, String> {
    let eq = spec.get("eq").and_then(Value::as_array).cloned().unwrap_or_default();
    if eq.len() > fields.len() {
        return Err("withIndex: more equalities than fields".into());
    }
    let mut prefix = Vec::new();
    for (pos, pair) in eq.iter().enumerate() {
        let name = pair.get(0).and_then(Value::as_str).unwrap_or("");
        if name != fields[pos] {
            return Err(format!(
                "withIndex: expected eq for {} (fields go in index order)",
                fields[pos]
            ));
        }
        encode_value(pair.get(1), &mut prefix);
    }
    let range = spec.get("range").filter(|r| !r.is_null());
    let Some(range) = range else {
        return Ok(Range {
            hi: successor(&prefix),
            lo: prefix,
        });
    };
    let name = range.get("field").and_then(Value::as_str).unwrap_or("");
    let Some(expected) = fields.get(eq.len()) else {
        return Err("withIndex: no field left for the range".into());
    };
    if name != expected {
        return Err(format!("withIndex: the range must be on {expected}"));
    }
    let point = |v: &Value| {
        let mut key = prefix.clone();
        encode_value(Some(v), &mut key);
        key
    };
    // Each bound only tightens: `{gte: 5, gt: 1}` ends up as `>= 5`.
    let mut lo = prefix.clone();
    let mut hi = successor(&prefix);
    let mut empty = false;
    let raise = |lo: &mut Vec<u8>, key: Vec<u8>| {
        if key > *lo {
            *lo = key;
        }
    };
    if let Some(v) = range.get("gte") {
        raise(&mut lo, point(v));
    }
    if let Some(v) = range.get("gt") {
        match successor(&point(v)) {
            Some(key) => raise(&mut lo, key),
            None => empty = true,
        }
    }
    let lower = |hi: &mut Option<Vec<u8>>, key: Option<Vec<u8>>| {
        if let Some(key) = key
            && hi.as_ref().is_none_or(|h| key < *h)
        {
            *hi = Some(key);
        }
    };
    if let Some(v) = range.get("lt") {
        lower(&mut hi, Some(point(v)));
    }
    if let Some(v) = range.get("lte") {
        lower(&mut hi, successor(&point(v)));
    }
    if empty {
        return Ok(Range { lo: vec![0xFF; 1], hi: Some(vec![0xFF; 1]) });
    }
    Ok(Range { lo, hi })
}

/// Filter from `.filter(q => …)`. Evaluated in the engine with the same ordering as the indexes.
pub fn eval(expr: &Value, doc: &Value) -> Result<bool, String> {
    let op = expr.get("op").and_then(Value::as_str).ok_or("filter: missing op")?;
    match op {
        "and" | "or" => {
            let args = expr.get("args").and_then(Value::as_array).ok_or("filter: missing args")?;
            let mut acc = op == "and";
            for arg in args {
                let hit = eval(arg, doc)?;
                if op == "and" {
                    acc &= hit;
                } else {
                    acc |= hit;
                }
            }
            Ok(acc)
        }
        "not" => Ok(!eval(expr.get("arg").ok_or("filter: missing arg")?, doc)?),
        "eq" | "neq" | "lt" | "lte" | "gt" | "gte" => {
            let l = operand(expr.get("l").ok_or("filter: missing l")?, doc)?;
            let r = operand(expr.get("r").ok_or("filter: missing r")?, doc)?;
            let ord = compare(l, r);
            Ok(match op {
                "eq" => ord == Ordering::Equal,
                "neq" => ord != Ordering::Equal,
                "lt" => ord == Ordering::Less,
                "lte" => ord != Ordering::Greater,
                "gt" => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            })
        }
        other => Err(format!("filter: unknown op {other}")),
    }
}

fn operand<'a>(node: &'a Value, doc: &'a Value) -> Result<Option<&'a Value>, String> {
    if let Some(path) = node.get("field").and_then(Value::as_str) {
        return Ok(field(doc, path));
    }
    if let Some(obj) = node.as_object()
        && obj.contains_key("lit")
    {
        return Ok(obj.get("lit"));
    }
    Err("invalid filter: operand".into())
}

pub fn validate_decl(table: &str, name: &str, fields: &[String]) -> Result<(), String> {
    if table.is_empty() || name.is_empty() {
        return Err("incomplete index".into());
    }
    if fields.is_empty() || fields.len() > MAX_FIELDS {
        return Err(format!("index {name} needs 1 to {MAX_FIELDS} fields"));
    }
    if fields.iter().any(|f| f.is_empty() || f.split('.').any(str::is_empty)) {
        return Err(format!("index {name} has an empty field"));
    }
    Ok(())
}

/// Documents per batch when building an index, and entries per batch when deleting it.
pub const BUILD_BATCH: i64 = 2000;

/// At startup: creates or rebuilds the entries of every index whose fields changed, and deletes
/// the entries of any index the scene no longer declares.
///
/// Works in batches of ids in order, each in its own short transaction: memory does not grow with
/// the table, no statement gets close to `statement_timeout`, and the whole table is not locked.
/// `index_defs.ready` stays false until it finishes and `build_cursor` stores the last id: an
/// interrupted startup resumes from there. Each batch reads its documents `FOR SHARE`, so a write
/// from this same binary (which already maintains the new index) waits for the batch and then
/// changes its key as usual; one that arrived earlier leaves the same key and `ON CONFLICT DO NOTHING`
/// keeps it.
///
/// It assumes the same as before: while the indexes change, no other process with a different
/// scene writes. An old engine does not maintain an index it does not know (it did not before
/// either: the `LOCK TABLE` only lasted for the rebuild). That is why an index change is deployed
/// by stopping the old process and starting the new one, not with a `vitral migrate` of the new
/// scene against the old engine while it is still running.
pub async fn prepare(
    pool: &PgPool,
    declared: &[(String, String, Vec<String>)],
) -> Result<(), String> {
    let e = |err: sqlx::Error| err.to_string();
    // Only one process builds at a time. The lock is session-level, on a dedicated connection
    // outside the pool: if the process dies or this task is cancelled, the connection closes and
    // the lock is released (a pooled connection would go back to the pool still holding it). It
    // also does not take a connection from the pool: with `DATABASE_POOL_SIZE=1` the batches
    // still have theirs.
    use sqlx::Connection as _;
    let mut lock = sqlx::postgres::PgConnection::connect_with(&*pool.connect_options())
        .await
        .map_err(e)?;
    sqlx::query("SELECT pg_advisory_lock(7243001)")
        .execute(&mut lock)
        .await
        .map_err(e)?;
    let out = prepare_locked(pool, declared).await;
    let _ = sqlx::query("SELECT pg_advisory_unlock(7243001)")
        .execute(&mut lock)
        .await;
    let _ = sqlx::Connection::close(lock).await;
    out
}

async fn prepare_locked(
    pool: &PgPool,
    declared: &[(String, String, Vec<String>)],
) -> Result<(), String> {
    let e = |err: sqlx::Error| err.to_string();
    let existing: Vec<(String, String, Value, bool, Option<String>)> = sqlx::query_as(
        "SELECT table_name, index_name, fields, ready, build_cursor FROM index_defs",
    )
    .fetch_all(pool)
    .await
    .map_err(e)?;
    for (table, name, fields) in declared {
        let fields_json = Value::from(fields.clone());
        let found = existing
            .iter()
            .find(|(t, n, _, _, _)| t == table && n == name);
        let cursor = match found {
            Some((_, _, f, true, _)) if *f == fields_json => continue,
            // The same definition, partly built: resume from its cursor.
            Some((_, _, f, false, cursor)) if *f == fields_json => cursor.clone(),
            _ => {
                // New, or with different fields: the old keys go first, then the new
                // definition is stored as unfinished. If it is interrupted before that, the next
                // startup sees different fields again and repeats the delete.
                delete_entries(pool, table, name).await?;
                sqlx::query(
                    "INSERT INTO index_defs (table_name, index_name, fields, ready, build_cursor) \
                     VALUES ($1, $2, $3, false, NULL) \
                     ON CONFLICT (table_name, index_name) \
                     DO UPDATE SET fields = EXCLUDED.fields, ready = false, build_cursor = NULL",
                )
                .bind(table)
                .bind(name)
                .bind(sqlx::types::Json(&fields_json))
                .execute(pool)
                .await
                .map_err(e)?;
                None
            }
        };
        build(pool, table, name, fields, cursor).await?;
    }
    // An index the scene no longer declares is deleted.
    for (table, name, _, _, _) in &existing {
        if !declared.iter().any(|(t, n, _)| t == table && n == name) {
            delete_entries(pool, table, name).await?;
            sqlx::query("DELETE FROM index_defs WHERE table_name = $1 AND index_name = $2")
                .bind(table)
                .bind(name)
                .execute(pool)
                .await
                .map_err(e)?;
        }
    }
    Ok(())
}

async fn build(
    pool: &PgPool,
    table: &str,
    name: &str,
    fields: &[String],
    mut cursor: Option<String>,
) -> Result<(), String> {
    let e = |err: sqlx::Error| format!("{err} in: index {table}.{name}");
    loop {
        let mut tx = pool.begin().await.map_err(e)?;
        let docs: Vec<(String, Value)> = sqlx::query_as(
            "SELECT id, data FROM documents WHERE table_name = $1 AND ($2::text IS NULL OR id > $2) \
             ORDER BY id LIMIT $3 FOR SHARE",
        )
        .bind(table)
        .bind(&cursor)
        .bind(BUILD_BATCH)
        .fetch_all(&mut *tx)
        .await
        .map_err(e)?;
        let last = docs.last().map(|(id, _)| id.clone());
        let (keys, ids): (Vec<Vec<u8>>, Vec<String>) = docs
            .into_iter()
            .map(|(id, data)| (doc_key(fields, &data, &id), id))
            .unzip();
        let finished = (ids.len() as i64) < BUILD_BATCH;
        if !ids.is_empty() {
            sqlx::query(
                "INSERT INTO index_entries (table_name, index_name, key, doc_id) \
                 SELECT $1, $2, k, d FROM unnest($3::bytea[], $4::text[]) AS u(k, d) \
                 ON CONFLICT (table_name, index_name, key) DO NOTHING",
            )
            .bind(table)
            .bind(name)
            .bind(&keys)
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .map_err(e)?;
        }
        if last.is_some() {
            cursor = last;
        }
        sqlx::query(
            "UPDATE index_defs SET build_cursor = $3, ready = $4 WHERE table_name = $1 AND index_name = $2",
        )
        .bind(table)
        .bind(name)
        .bind(if finished { None } else { cursor.as_deref() })
        .bind(finished)
        .execute(&mut *tx)
        .await
        .map_err(e)?;
        tx.commit().await.map_err(e)?;
        if finished {
            return Ok(());
        }
    }
}

/// Deletes an index's entries in batches (a DELETE of millions of rows would exceed
/// `statement_timeout` and put the whole delete in a single transaction).
async fn delete_entries(pool: &PgPool, table: &str, name: &str) -> Result<(), String> {
    // By key range with a cursor: each batch starts after the previous one, so it does not
    // rescan the dead tuples left by batches already deleted (with no vacuum in between, that
    // made each batch slower until it exceeded statement_timeout at hundreds of thousands).
    // The first round starts at the empty key (the smallest), inclusive; the rest start after `after`.
    let mut after: Vec<u8> = Vec::new();
    let mut op = ">=";
    loop {
        let upto: Option<Vec<u8>> = sqlx::query_scalar(&format!(
            "SELECT key FROM ( \
               SELECT key FROM index_entries WHERE table_name = $1 AND index_name = $2 \
                 AND key {op} $3 ORDER BY key LIMIT $4) s \
             ORDER BY key DESC LIMIT 1"
        ))
        .bind(table)
        .bind(name)
        .bind(&after)
        .bind(BUILD_BATCH * 5)
        .fetch_optional(pool)
        .await
        .map_err(|err| format!("{err} in: delete index {table}.{name}"))?;
        let Some(upto) = upto else {
            return Ok(());
        };
        sqlx::query(&format!(
            "DELETE FROM index_entries WHERE table_name = $1 AND index_name = $2 \
               AND key {op} $3 AND key <= $4"
        ))
        .bind(table)
        .bind(name)
        .bind(&after)
        .bind(&upto)
        .execute(pool)
        .await
        .map_err(|err| format!("{err} in: delete index {table}.{name}"))?;
        after = upto;
        op = ">";
    }
}

/// In the same transaction as the write: deletes the old key and inserts the new one.
pub async fn sync_document(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    after: Option<&Value>,
) -> Result<(), Fail> {
    let indexes = {
        let registry = session
            .registry
            .lock()
            .map_err(|_| Fail::Internal("registry lock poisoned".into()))?;
        registry.indexes_for(table)
    };
    for (name, fields) in indexes {
        sqlx::query("DELETE FROM index_entries WHERE table_name = $1 AND index_name = $2 AND doc_id = $3")
            .bind(table)
            .bind(&name)
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(|err| map_sql(session, err))?;
        if let Some(doc) = after {
            sqlx::query(
                "INSERT INTO index_entries (table_name, index_name, key, doc_id) VALUES ($1, $2, $3, $4)",
            )
            .bind(table)
            .bind(&name)
            .bind(doc_key(&fields, doc, id))
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(|err| map_sql(session, err))?;
        }
    }
    Ok(())
}

/// `ctx.db.query(t).withIndex(…).filter(…).order(…).take(n) | .paginate(…)`.
pub async fn run_query(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    spec: Value,
) -> Result<Value, Fail> {
    let user = Fail::User;
    let table = spec.get("table").and_then(Value::as_str).ok_or_else(|| user("missing table".into()))?.to_string();
    let index = spec.get("index").and_then(Value::as_str).ok_or_else(|| user("missing index".into()))?.to_string();
    let fields = {
        let registry = session.registry.lock().map_err(|_| Fail::Internal("registry lock poisoned".into()))?;
        registry
            .index_fields(&table, &index)
            .ok_or_else(|| user(format!("undeclared index: {table}.{index}")))?
    };
    let range = bounds(&fields, spec.get("range").unwrap_or(&Value::Null)).map_err(user)?;
    let desc = match spec.get("order").and_then(Value::as_str).unwrap_or("asc") {
        "asc" => false,
        "desc" => true,
        _ => return Err(user("order must be asc or desc".into())),
    };
    let filter = spec.get("filter").filter(|f| !f.is_null()).cloned();
    let paginate = spec.get("paginate").and_then(Value::as_bool).unwrap_or(false);
    let limit = match spec.get("limit") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_f64().filter(|n| n.fract() == 0.0 && *n >= 0.0).ok_or_else(|| user("take/numItems must be an integer ≥ 0".into()))?;
            Some(n as usize)
        }
    };
    if paginate && limit.is_none() {
        return Err(user("paginate requires numItems".into()));
    }
    if paginate && limit == Some(0) {
        return Err(user("numItems must be ≥ 1".into()));
    }
    if limit.is_some_and(|n| paginate && n > MAX_PAGE) {
        return Err(user(format!("numItems exceeds {MAX_PAGE}")));
    }
    // The cursor is the last key returned; the page continues strictly after it.
    let mut scan = range.clone();
    let incoming_cursor = spec
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    if let Some(cursor) = incoming_cursor.as_deref() {
        let key = decode_cursor(cursor).ok_or_else(|| user("invalid cursor".into()))?;
        if desc {
            scan.hi = Some(match scan.hi {
                Some(hi) if hi < key => hi,
                _ => key,
            });
        } else {
            let mut after = key;
            after.push(0);
            if after > scan.lo {
                scan.lo = after;
            }
        }
    }
    let want = limit.unwrap_or(LIST_CAP + 1);
    let mut out: Vec<Value> = Vec::new();
    let mut last_key: Option<Vec<u8>> = None;
    let mut exhausted = false;
    let mut window = scan.clone();
    while out.len() < want {
        if window.hi.as_ref().is_some_and(|hi| *hi <= window.lo) {
            exhausted = true;
            break;
        }
        let rows: Vec<(Vec<u8>, Value)> = sqlx::query_as(if desc {
            "SELECT e.key, d.data FROM index_entries e JOIN documents d \
               ON d.table_name = e.table_name AND d.id = e.doc_id \
             WHERE e.table_name = $1 AND e.index_name = $2 AND e.key >= $3 AND ($4::bytea IS NULL OR e.key < $4) \
             ORDER BY e.key DESC LIMIT $5"
        } else {
            "SELECT e.key, d.data FROM index_entries e JOIN documents d \
               ON d.table_name = e.table_name AND d.id = e.doc_id \
             WHERE e.table_name = $1 AND e.index_name = $2 AND e.key >= $3 AND ($4::bytea IS NULL OR e.key < $4) \
             ORDER BY e.key ASC LIMIT $5"
        })
        .bind(&table)
        .bind(&index)
        .bind(&window.lo)
        .bind(&window.hi)
        .bind(SCAN_BATCH)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| map_sql(session, err))?;
        let got = rows.len() as i64;
        for (key, data) in rows {
            if desc {
                window.hi = Some(key.clone());
            } else {
                let mut next = key.clone();
                next.push(0);
                window.lo = next;
            }
            let keep = match &filter {
                Some(expr) => eval(expr, &data).map_err(user)?,
                None => true,
            };
            if keep {
                out.push(data);
            }
            last_key = Some(key);
            if out.len() >= want {
                break;
            }
        }
        if got < SCAN_BATCH && out.len() < want {
            exhausted = true;
            break;
        }
    }
    if limit.is_none() && out.len() > LIST_CAP {
        return Err(user(format!("the query exceeds {LIST_CAP} documents; use take or paginate")));
    }
    // What was read: from the edge of the range to the last key seen (or all of it, if exhausted).
    let read = if exhausted {
        scan.clone()
    } else if let Some(key) = &last_key {
        if desc {
            Range { lo: key.clone(), hi: scan.hi.clone() }
        } else {
            let mut hi = key.clone();
            hi.push(0);
            Range { lo: scan.lo.clone(), hi: Some(hi) }
        }
    } else {
        scan.clone()
    };
    // With `eq("tenantId", t)` as the first field, the whole range falls inside tenant t.
    let tenant = (fields.first().map(String::as_str) == Some("tenantId"))
        .then(|| spec.get("range")?.get("eq")?.get(0)?.as_array().cloned())
        .flatten()
        .filter(|pair| pair.len() == 2 && pair[0] == "tenantId")
        .and_then(|pair| pair[1].as_str().map(str::to_string));
    session.read(Read::Index { table: table.clone(), fields: fields.clone(), range: read, tenant: None }, tenant.as_deref());
    for doc in &out {
        if let Some(id) = doc.get("id").and_then(Value::as_str) {
            let t = doc.get("tenantId").and_then(Value::as_str);
            session.read(Read::Point { table: table.clone(), id: id.to_string(), tenant: None }, t);
        }
    }
    if !paginate {
        return Ok(Value::Array(out));
    }
    let cursor = match &last_key {
        Some(key) => encode_cursor(key),
        None => incoming_cursor.unwrap_or_default(),
    };
    let mut page = Map::new();
    page.insert("page".into(), Value::Array(out));
    page.insert("isDone".into(), Value::Bool(exhausted));
    page.insert("continueCursor".into(), Value::String(cursor));
    Ok(Value::Object(page))
}

pub fn encode_cursor(key: &[u8]) -> String {
    let mut s = String::with_capacity(key.len() * 2);
    for b in key {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn decode_cursor(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || text.len() > 8192 {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn enc(v: Value) -> Vec<u8> {
        let mut out = Vec::new();
        encode_value(Some(&v), &mut out);
        out
    }

    #[test]
    fn byte_order_is_value_order() {
        let ordered = [
            json!(null),
            json!(-1e300),
            json!(-2.5),
            json!(-1),
            json!(0),
            json!(0.5),
            json!(1),
            json!(2),
            json!(10),
            json!(1e300),
            json!(""),
            json!("a"),
            json!("a\u{0}"),
            json!("ab"),
            json!("b"),
            json!(false),
            json!(true),
        ];
        for pair in ordered.windows(2) {
            assert!(enc(pair[0].clone()) < enc(pair[1].clone()), "{} < {}", pair[0], pair[1]);
        }
        let mut missing = Vec::new();
        encode_value(None, &mut missing);
        assert!(missing < enc(json!(null)));
        assert_eq!(enc(json!(1)), enc(json!(1.0)));
        assert_eq!(enc(json!(0)), enc(json!(-0.0)));
    }

    #[test]
    fn ranges_respect_prefix_and_bounds() {
        let fields = vec!["channel".to_string(), "t".to_string()];
        let doc = |c: &str, t: i64, id: &str| doc_key(&fields, &json!({"channel": c, "t": t}), id);
        let r = bounds(&fields, &json!({"eq": [["channel", "a"]], "range": {"field": "t", "gte": 10, "lt": 20}})).unwrap();
        assert!(r.contains(&doc("a", 10, "x")));
        assert!(r.contains(&doc("a", 19, "x")));
        assert!(!r.contains(&doc("a", 20, "x")));
        assert!(!r.contains(&doc("a", 9, "x")));
        assert!(!r.contains(&doc("b", 15, "x")));
        let r = bounds(&fields, &json!({"eq": [["channel", "a"]], "range": {"field": "t", "gt": 10, "lte": 20}})).unwrap();
        assert!(!r.contains(&doc("a", 10, "zzz")));
        assert!(r.contains(&doc("a", 20, "zzz")));
        let all = bounds(&fields, &json!({"eq": []})).unwrap();
        assert!(all.contains(&doc("z", 1, "a")));
        assert!(bounds(&fields, &json!({"eq": [["t", 1]]})).is_err());
        assert!(bounds(&fields, &json!({"eq": [], "range": {"field": "t", "gt": 1}})).is_err());
    }

    #[test]
    fn filters_with_or_and_not() {
        let doc = json!({"kind": "a", "n": 5, "x": {"y": "z"}});
        let f = json!({"op": "or", "args": [
            {"op": "eq", "l": {"field": "kind"}, "r": {"lit": "b"}},
            {"op": "and", "args": [
                {"op": "gte", "l": {"field": "n"}, "r": {"lit": 5}},
                {"op": "not", "arg": {"op": "eq", "l": {"field": "x.y"}, "r": {"lit": "w"}}}
            ]}
        ]});
        assert!(eval(&f, &doc).unwrap());
        let f = json!({"op": "lt", "l": {"field": "missing"}, "r": {"lit": null}});
        assert!(eval(&f, &doc).unwrap());
    }

    #[test]
    fn cursor_round_trip() {
        let key = vec![0, 1, 0xFF, 0x10];
        assert_eq!(decode_cursor(&encode_cursor(&key)), Some(key));
        assert_eq!(decode_cursor("zz"), None);
    }

    #[test]
    fn bounds_only_tighten() {
        let fields = vec!["n".to_string()];
        let a = bounds(&fields, &json!({"range": {"field": "n", "gte": 5, "gt": 1}})).unwrap();
        let b = bounds(&fields, &json!({"range": {"field": "n", "gte": 5}})).unwrap();
        assert_eq!(a.lo, b.lo);
        let c = bounds(&fields, &json!({"range": {"field": "n", "lt": 3, "lte": 9}})).unwrap();
        let d = bounds(&fields, &json!({"range": {"field": "n", "lt": 3}})).unwrap();
        assert_eq!(c.hi, d.hi);
    }
}