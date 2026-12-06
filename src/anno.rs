use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A read recorded while a query or a mutation handler runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Read {
    Point {
        table: String,
        id: String,
        /// The only tenant whose commits can affect this read, when it was known while reading
        /// (filled by `Session::read` from its hint). `None`: unknown, so any tenant's coarse
        /// change may hit it.
        tenant: Option<String>,
    },
    Equality {
        table: String,
        equals: Map<String, Value>,
    },
    Collection {
        table: String,
        tenant_id: String,
        field: String,
    },
    /// Key range of a declared index (`withIndex`).
    Index {
        table: String,
        fields: Vec<String>,
        range: crate::indexes::Range,
        /// Same meaning as on `Point`.
        tenant: Option<String>,
    },
    /// Liveness read of `auth_sessions`. It is not a document: the scene cannot name it.
    /// Fan-out wakes it with a commit whose table is `auth_sessions` and whose id is the `sid`.
    Session {
        sid: String,
    },
}

/// One element of `commits.changed`. `before` / `after` are the full `data`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub table: String,
    pub id: String,
    #[serde(rename = "tenantId")]
    pub tenant_id: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

pub fn record_change(
    changes: &mut Vec<Change>,
    table: &str,
    id: &str,
    tenant_id: &str,
    before: Option<Value>,
    after: Option<Value>,
) {
    if let Some(existing) = changes
        .iter_mut()
        .find(|change| change.table == table && change.id == id)
    {
        existing.tenant_id = tenant_id.to_string();
        existing.after = after;
        return;
    }
    changes.push(Change {
        table: table.to_string(),
        id: id.to_string(),
        tenant_id: tenant_id.to_string(),
        before,
        after,
    });
}

pub fn overlaps(reads: &[Read], changes: &[Change]) -> bool {
    reads
        .iter()
        .any(|read| changes.iter().any(|change| hit(read, change)))
}

impl Read {
    /// Records the tenant a `Point` or `Index` read is confined to (other reads name theirs).
    pub fn set_tenant(&mut self, hint: &str) {
        if let Read::Point { tenant, .. } | Read::Index { tenant, .. } = self {
            *tenant = Some(hint.to_string());
        }
    }

    pub fn table(&self) -> &str {
        match self {
            Read::Point { table, .. }
            | Read::Equality { table, .. }
            | Read::Collection { table, .. }
            | Read::Index { table, .. } => table,
            Read::Session { .. } => "auth_sessions",
        }
    }
}

/// The changes in a batch of commits, grouped by table. Fan-out checks each subscription only
/// against changes to the tables it read, instead of every commit against every subscription.
/// The index keys of each change are computed once per field list and reused for all
/// subscriptions, instead of once per (subscription, change): at 50 tenants that was most of
/// the fan-out CPU.
#[derive(Default)]
pub struct ChangeIndex<'a> {
    by_table: std::collections::HashMap<&'a str, Vec<(i64, &'a Change)>>,
    keys: std::cell::RefCell<KeyMemo<'a>>,
}

/// (table, index fields) -> keys of its changes.
type KeyMemo<'a> =
    std::collections::HashMap<(&'a str, Vec<String>), std::rc::Rc<Vec<IndexedChange>>>;

/// A change as seen by an index: its num, whether any field was trimmed, and the keys of
/// `before` and `after` (whichever exist).
struct IndexedChange {
    num: i64,
    omitted: bool,
    keys: Vec<Vec<u8>>,
    /// The change is coarse (`$unknown` before/after): the tenant it names, `*` for all.
    coarse: Option<String>,
}

impl<'a> ChangeIndex<'a> {
    /// `batch`: (commit num, its changes), in any order.
    pub fn new(batch: &'a [(i64, Vec<Change>)]) -> Self {
        let mut by_table: std::collections::HashMap<&'a str, Vec<(i64, &'a Change)>> =
            Default::default();
        for (num, changes) in batch {
            for change in changes {
                by_table
                    .entry(change.table.as_str())
                    .or_default()
                    .push((*num, change));
            }
        }
        Self {
            by_table,
            keys: Default::default(),
        }
    }

    /// The keys of the changes to `table` for `fields`, computed the first time.
    fn index_keys(&self, table: &'a str, fields: &[String]) -> std::rc::Rc<Vec<IndexedChange>> {
        let mut memo = self.keys.borrow_mut();
        if let Some(found) = memo.get(&(table, fields.to_vec())) {
            return std::rc::Rc::clone(found);
        }
        let changes = self.by_table.get(table).map(Vec::as_slice).unwrap_or(&[]);
        let built: Vec<IndexedChange> = changes
            .iter()
            .map(|(num, change)| {
                let docs = [change.before.as_ref(), change.after.as_ref()];
                let docs = docs.into_iter().flatten();
                IndexedChange {
                    num: *num,
                    coarse: coarse_tenant(change).map(str::to_string),
                    omitted: docs.clone().any(|doc| {
                        fields
                            .iter()
                            .any(|f| crate::indexes::field(doc, f).is_some_and(is_omitted))
                    }),
                    keys: docs
                        .map(|doc| crate::indexes::doc_key(fields, doc, &change.id))
                        .collect(),
                }
            })
            .collect();
        let built = std::rc::Rc::new(built);
        memo.insert((table, fields.to_vec()), std::rc::Rc::clone(&built));
        built
    }

    /// The first commit after `after` that touches this read.
    fn first_touch_one(&self, read: &Read, after: i64) -> Option<i64> {
        // A global change (`table: "*"`, from `TRUNCATE documents`) touches every document read.
        // Only a coarse one counts: a document table literally named `*` is an ordinary table.
        let global = if matches!(read, Read::Session { .. }) {
            None
        } else {
            self.by_table.get(GLOBAL).and_then(|changes| {
                changes
                    .iter()
                    .filter(|(num, change)| *num > after && is_global(change))
                    .map(|(num, _)| *num)
                    .min()
            })
        };
        let own = self.first_touch_in_table(read, after);
        match (global, own) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn first_touch_in_table(&self, read: &Read, after: i64) -> Option<i64> {
        let (table, changes) = self.by_table.get_key_value(read.table())?;
        if let Read::Index { fields, range, tenant, .. } = read {
            return self
                .index_keys(table, fields)
                .iter()
                .filter(|c| {
                    c.num > after
                        && match &c.coarse {
                            Some(owner) => coarse_hits(tenant.as_deref(), owner),
                            None => c.omitted || c.keys.iter().any(|k| range.contains(k)),
                        }
                })
                .map(|c| c.num)
                .min();
        }
        changes
            .iter()
            .filter(|(num, change)| *num > after && hit(read, change))
            .map(|(num, _)| *num)
            .min()
    }

    /// The first commit after `after` that touches any of these reads.
    pub fn first_touch(&self, reads: &[Read], after: i64) -> Option<i64> {
        reads
            .iter()
            .filter_map(|read| self.first_touch_one(read, after))
            .min()
    }

    /// Does any change in a commit after `after` touch any of these reads?
    pub fn touches(&self, reads: &[Read], after: i64) -> bool {
        self.first_touch(reads, after).is_some()
    }
}

/// `Change.table` of a change that touches every table (`TRUNCATE documents`).
pub const GLOBAL: &str = "*";
/// `Change.tenant_id` of a change that touches every tenant of its table.
pub const ALL_TENANTS: &str = "*";

/// Marker value of `before` / `after` in a coarse change: the rows are not listed, only the
/// (table, tenant) they belong to. Written by the external-writes triggers.
pub fn is_unknown(value: &Value) -> bool {
    value.as_object().is_some_and(|o| o.len() == 1 && o.get("$unknown") == Some(&Value::Bool(true)))
}

/// The tenant a coarse change (`$unknown` rows) names; `None` for an ordinary change.
fn coarse_tenant(change: &Change) -> Option<&str> {
    let unknown = [change.before.as_ref(), change.after.as_ref()]
        .into_iter()
        .flatten()
        .any(is_unknown);
    unknown.then_some(change.tenant_id.as_str())
}

/// A coarse change that also names one document: `before` is the marker, `after` is empty and
/// `id` is the document. Subscribers and the commit validation treat it like any coarse change
/// of its tenant (the `id` plays no part); the external-writes reconciler rebuilds only that
/// document. Written by `POST /admin/external-write` (`exthint.rs`) for a hint with `ids`.
pub fn is_row_hint(change: &Change) -> bool {
    change.before.as_ref().is_some_and(is_unknown) && change.after.is_none()
}

/// A change to every table: `table: "*"` AND the coarse marker. The triggers always write both;
/// without the marker a table named `*` is an ordinary table.
fn is_global(change: &Change) -> bool {
    change.table == GLOBAL && coarse_tenant(change).is_some()
}

/// A coarse change for every tenant of its table (`TRUNCATE`, a tenant mismatch, too many
/// tenants in a transaction). A global change is one, with table `*`.
pub fn is_table_wide(change: &Change) -> bool {
    coarse_tenant(change) == Some(ALL_TENANTS)
}

/// What a coarse change of `owner` (a tenant, or `*`) does to a read confined to `tenant`.
/// A read whose tenant is not known is hit by every tenant's coarse change: over-invalidated,
/// never missed.
fn coarse_hits(tenant: Option<&str>, owner: &str) -> bool {
    owner == ALL_TENANTS || tenant.is_none_or(|t| t == owner)
}

fn hit(read: &Read, change: &Change) -> bool {
    if let Read::Session { sid } = read {
        return change.table == "auth_sessions" && change.id == *sid;
    }
    if is_global(change) {
        return true;
    }
    if let Some(owner) = coarse_tenant(change) {
        if change.table != read.table() {
            return false;
        }
        return match read {
            Read::Point { tenant, .. } | Read::Index { tenant, .. } => coarse_hits(tenant.as_deref(), owner),
            Read::Equality { equals, .. } => {
                coarse_hits(equals.get("tenantId").and_then(Value::as_str), owner)
            }
            Read::Collection { tenant_id, .. } => coarse_hits(Some(tenant_id), owner),
            Read::Session { .. } => false,
        };
    }
    match read {
        Read::Point { table, id, .. } => change.table == *table && change.id == *id,
        Read::Equality { table, equals } => {
            change.table == *table
                && (matches_where(change.after.as_ref(), equals)
                    || matches_where(change.before.as_ref(), equals))
        }
        Read::Index { table, fields, .. }
            if change.table == *table
                && [change.before.as_ref(), change.after.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|doc| fields.iter().any(|f| crate::indexes::field(doc, f).is_some_and(is_omitted))) =>
        {
            // A field trimmed by `slim`: the key is unknown, so it counts as touched.
            true
        }
        Read::Index {
            table,
            fields,
            range,
            ..
        } => {
            change.table == *table
                && [change.before.as_ref(), change.after.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|doc| range.contains(&crate::indexes::doc_key(fields, doc, &change.id)))
        }
        Read::Collection {
            table,
            tenant_id,
            field: _,
        } => {
            change.table == *table
                && (tenant_of(change.after.as_ref()) == Some(tenant_id.as_str())
                    || tenant_of(change.before.as_ref()) == Some(tenant_id.as_str())
                    || change.tenant_id == *tenant_id)
        }
        Read::Session { .. } => false,
    }
}

fn tenant_of(doc: Option<&Value>) -> Option<&str> {
    doc.and_then(|doc| doc.get("tenantId")).and_then(|v| v.as_str())
}

fn matches_where(doc: Option<&Value>, equals: &Map<String, Value>) -> bool {
    let Some(doc) = doc else {
        return false;
    };
    equals.iter().all(|(key, expected)| {
        doc.get(key)
            .map(|got| is_omitted(got) || json_eq(got, expected))
            .unwrap_or(false)
    })
}

pub fn json_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        _ => left == right,
    }
}

/// Normalizes integers that arrive from V8 as f64 so jsonb stores them as integers
/// and the next read sees them the same way.
pub fn normalize(value: Value) -> Value {
    match value {
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Value::from(int)
            } else if let Some(float) = number.as_f64() {
                if float.is_finite()
                    && float.fract() == 0.0
                    && float >= i64::MIN as f64
                    && float <= i64::MAX as f64
                {
                    Value::from(float as i64)
                } else {
                    Value::Number(number)
                }
            } else {
                Value::Number(number)
            }
        }
        Value::Array(items) => Value::Array(items.into_iter().map(normalize).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key, normalize(item));
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Values larger than this (as JSON) are not stored in `commits.changed`: they are replaced with
/// `{"$omitted": true}` and anything compared against them counts as a match. The commit is only
/// used to decide what it touched; a long text or a 128-float vector almost never changes that
/// answer, and they made up most of each row (written while holding the lock and read on every
/// validation and every fan-out pass).
pub const SLIM_MAX: usize = 128;

pub fn is_omitted(value: &Value) -> bool {
    value.as_object().is_some_and(|o| o.len() == 1 && o.get("$omitted") == Some(&Value::Bool(true)))
}

fn slim_doc(doc: &Value) -> Value {
    let Some(obj) = doc.as_object() else {
        return doc.clone();
    };
    let mut out = Map::new();
    for (key, value) in obj {
        let big = match value {
            Value::String(text) => text.len() > SLIM_MAX,
            Value::Array(_) | Value::Object(_) => serde_json::to_string(value).map_or(true, |t| t.len() > SLIM_MAX),
            _ => false,
        };
        let keep = !big || key == "id" || key == "tenantId";
        out.insert(key.clone(), if keep { value.clone() } else { serde_json::json!({"$omitted": true}) });
    }
    Value::Object(out)
}

/// Trimmed copy of the changes for `commits.changed` (see `SLIM_MAX`).
pub fn slim(changes: &[Change]) -> Vec<Change> {
    changes
        .iter()
        .map(|c| Change {
            table: c.table.clone(),
            id: c.id.clone(),
            tenant_id: c.tenant_id.clone(),
            before: c.before.as_ref().map(slim_doc),
            after: c.after.as_ref().map(slim_doc),
        })
        .collect()
}

/// Which locks a commit takes. Each tenant has its own; a commit that only reads and writes
/// data of known tenants takes those (plus the shared scope lock), so two different tenants
/// validate and write in parallel. If some read cannot be attributed to a tenant
/// (a `get` without a tenant that found nothing, a `list` without `tenantId`...), it takes the
/// exclusive scope lock: as before, nobody else validates at the same time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    All,
    /// Sorted and deduplicated (the order avoids deadlocks).
    Tenants(Vec<String>),
}

/// The tenant of a read, if it can be known. `hints` carries it for point (and index) reads
/// that knew it when reading, by position in `reads`.
fn read_tenant<'a>(i: usize, read: &'a Read, hints: &'a std::collections::HashMap<usize, String>) -> Option<&'a str> {
    match read {
        Read::Collection { tenant_id, .. } => Some(tenant_id),
        Read::Equality { equals, .. } => equals.get("tenantId").and_then(Value::as_str),
        Read::Point { .. } | Read::Index { .. } => hints.get(&i).map(String::as_str),
        // Not a document: it does not force the exclusive scope. `scope` skips it.
        Read::Session { .. } => None,
    }
}

pub fn scope(reads: &[Read], hints: &std::collections::HashMap<usize, String>, changes: &[Change]) -> Scope {
    let mut tenants = std::collections::BTreeSet::new();
    for (i, read) in reads.iter().enumerate() {
        if matches!(read, Read::Session { .. }) {
            continue;
        }
        match read_tenant(i, read, hints) {
            Some(t) => {
                tenants.insert(t.to_string());
            }
            None => return Scope::All,
        }
    }
    for change in changes {
        tenants.insert(change.tenant_id.clone());
        for doc in [change.before.as_ref(), change.after.as_ref()].into_iter().flatten() {
            if let Some(t) = tenant_of(Some(doc)) {
                tenants.insert(t.to_string());
            }
        }
    }
    Scope::Tenants(tenants.into_iter().collect())
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn change(table: &str, id: &str, tenant: &str, after: Value) -> Change {
        Change { table: table.into(), id: id.into(), tenant_id: tenant.into(), before: None, after: Some(after) }
    }

    #[test]
    fn scope_collects_read_and_written_tenants() {
        let reads = vec![
            Read::Collection { table: "n".into(), tenant_id: "b".into(), field: "x".into() },
            Read::Equality { table: "n".into(), equals: json!({"tenantId": "c", "k": 1}).as_object().unwrap().clone() },
            Read::Point { table: "n".into(), id: "1".into(), tenant: None },
        ];
        let hints = HashMap::from([(2, "a".to_string())]);
        let changes = vec![change("n", "2", "d", json!({"tenantId": "d"}))];
        assert_eq!(scope(&reads, &hints, &changes), Scope::Tenants(vec!["a".into(), "b".into(), "c".into(), "d".into()]));
        assert_eq!(scope(&reads, &HashMap::new(), &changes), Scope::All, "a get without a known tenant");
        let list = vec![Read::Equality { table: "n".into(), equals: json!({"k": 1}).as_object().unwrap().clone() }];
        assert_eq!(scope(&list, &HashMap::new(), &[]), Scope::All, "a list without tenantId");
        assert_eq!(scope(&[], &HashMap::new(), &[]), Scope::Tenants(vec![]));
    }

    #[test]
    fn slim_trims_and_compares_as_match() {
        let long = "x".repeat(SLIM_MAX + 1);
        let full = change("n", "1", "t", json!({"id": "1", "tenantId": "t", "text": long, "k": 2, "v": vec![0.5; 64]}));
        let slimmed = slim(std::slice::from_ref(&full));
        let after = slimmed[0].after.as_ref().unwrap();
        assert!(is_omitted(&after["text"]) && is_omitted(&after["v"]));
        assert_eq!(after["k"], 2);
        assert_eq!(after["tenantId"], "t");
        let by_text = Read::Equality { table: "n".into(), equals: json!({"text": "other"}).as_object().unwrap().clone() };
        let by_k = Read::Equality { table: "n".into(), equals: json!({"k": 3}).as_object().unwrap().clone() };
        assert!(overlaps(std::slice::from_ref(&by_text), &slimmed), "trimmed counts as touched");
        assert!(!overlaps(&[by_k], &slimmed), "what is stored is really compared");
        let idx = Read::Index {
            table: "n".into(),
            fields: vec!["text".into()],
            range: crate::indexes::Range { lo: vec![0xff], hi: Some(vec![0xff, 0xff]) },
            tenant: None,
        };
        assert!(overlaps(&[idx], &slimmed));
    }
}

#[cfg(test)]
mod change_index_tests {
    use super::{Change, ChangeIndex, Read};
    use serde_json::json;

    fn change(table: &str, id: &str, tenant: &str) -> Change {
        Change {
            table: table.into(),
            id: id.into(),
            tenant_id: tenant.into(),
            before: None,
            after: Some(json!({"tenantId": tenant})),
        }
    }

    #[test]
    fn only_checks_read_tables_and_later_commits() {
        let batch = vec![(5, vec![change("notes", "a", "t1")]), (7, vec![change("calls", "b", "t1"), change("notes", "c", "t2")])];
        let index = ChangeIndex::new(&batch);
        let point = |table: &str, id: &str| Read::Point { table: table.into(), id: id.into(), tenant: None };
        assert!(index.touches(&[point("notes", "a")], 4));
        assert!(!index.touches(&[point("notes", "a")], 5), "an already seen commit does not count");
        assert!(index.touches(&[point("notes", "c")], 5));
        assert!(!index.touches(&[point("events", "a")], 0), "another table is not checked");
        let tenant = Read::Collection { table: "notes".into(), tenant_id: "t2".into(), field: "x".into() };
        assert!(index.touches(std::slice::from_ref(&tenant), 6));
        assert!(!index.touches(&[tenant], 7));
        assert!(!ChangeIndex::new(&[]).touches(&[point("notes", "a")], 0));
    }
}

#[cfg(test)]
mod change_index_parity_tests {
    use super::{Change, ChangeIndex, Read, Scope, hit, overlaps, scope};
    use serde_json::json;
    use std::collections::HashMap;

    /// The memoized keys give the same result as comparing each (read, change) by hand, including
    /// `before`, deletes, fields trimmed by `slim` and two field lists on the same table.
    #[test]
    fn memoized_keys_match_hit() {
        let mut batch = Vec::new();
        for num in 1..=12i64 {
            let t = format!("t{}", num % 3);
            let room = json!(num % 4);
            let doc = json!({"tenantId": t, "room": room, "k": num});
            let before = (num % 2 == 0).then(|| json!({"tenantId": "t9", "room": 1, "k": 0}));
            let after = if num == 7 {
                None
            } else if num == 9 {
                Some(json!({"tenantId": {"$omitted": true}, "room": 2}))
            } else {
                Some(doc)
            };
            let change = Change {
                table: "events".into(),
                id: format!("e{num}"),
                tenant_id: t,
                before,
                after,
            };
            batch.push((num, vec![change]));
        }
        let index = ChangeIndex::new(&batch);
        let by_room = vec!["tenantId".to_string(), "room".to_string()];
        let by_tenant = vec!["tenantId".to_string()];
        let mut reads = Vec::new();
        for t in ["t0", "t1", "t2", "t9", "zz"] {
            reads.push(Read::Index {
                table: "events".into(),
                fields: by_tenant.clone(),
                range: crate::indexes::bounds(&by_tenant, &json!({"eq": [["tenantId", t]]}))
                    .unwrap(),
                tenant: None,
            });
            for room in 0..4 {
                reads.push(Read::Index {
                    table: "events".into(),
                    fields: by_room.clone(),
                    range: crate::indexes::bounds(
                        &by_room,
                        &json!({"eq": [["tenantId", t], ["room", room]]}),
                    )
                    .unwrap(),
                    tenant: None,
                });
            }
        }
        reads.push(Read::Point {
            table: "events".into(),
            id: "e3".into(),
            tenant: None,
        });
        for read in &reads {
            for after in 0..=12 {
                let naive = batch
                    .iter()
                    .filter(|(num, changes)| *num > after && changes.iter().any(|c| hit(read, c)))
                    .map(|(num, _)| *num)
                    .min();
                assert_eq!(
                    index.first_touch(std::slice::from_ref(read), after),
                    naive,
                    "{read:?} after {after}"
                );
            }
        }
        let all = index.first_touch(&reads, 0);
        assert_eq!(all, Some(1));
    }

    #[test]
    fn session_read_only_touches_that_sid() {
        let row = |id: &str| Change {
            table: "auth_sessions".into(),
            id: id.into(),
            tenant_id: String::new(),
            before: Some(json!({"revokedAt": null})),
            after: Some(json!({"revokedAt": true})),
        };
        let read = Read::Session { sid: "sess-a".into() };
        let mine = row("sess-a");
        let other = row("sess-b");
        let note = Change {
            table: "notes".into(),
            id: "n1".into(),
            tenant_id: "t".into(),
            before: None,
            after: Some(json!({"id": "n1", "tenantId": "t", "kind": "n"})),
        };
        assert!(overlaps(std::slice::from_ref(&read), std::slice::from_ref(&mine)));
        assert!(!overlaps(std::slice::from_ref(&read), std::slice::from_ref(&other)));
        assert!(!overlaps(std::slice::from_ref(&read), std::slice::from_ref(&note)));
        let batch = [
            (1, vec![note.clone(), other.clone()]),
            (4, vec![mine.clone()]),
        ];
        let index = ChangeIndex::new(&batch);
        assert_eq!(index.first_touch(std::slice::from_ref(&read), 0), Some(4));
        assert_eq!(index.first_touch(std::slice::from_ref(&read), 4), None);
        let notes = Read::Equality {
            table: "notes".into(),
            equals: json!({"kind": "n"}).as_object().unwrap().clone(),
        };
        assert!(!overlaps(std::slice::from_ref(&notes), std::slice::from_ref(&mine)));
        assert_eq!(
            scope(std::slice::from_ref(&read), &HashMap::new(), &[]),
            Scope::Tenants(vec![]),
            "the session does not force the project-wide scope"
        );
        assert_eq!(
            scope(&[notes, read], &HashMap::new(), &[]),
            Scope::All,
            "a list without a tenant is still exclusive"
        );
    }
}

#[cfg(test)]
mod coarse_tests {
    use super::{Change, ChangeIndex, Read, is_row_hint, overlaps, slim};
    use serde_json::{json, Value};

    fn coarse(table: &str, tenant: &str) -> Change {
        Change {
            table: table.into(),
            id: "*".into(),
            tenant_id: tenant.into(),
            before: Some(json!({"$unknown": true})),
            after: Some(json!({"$unknown": true})),
        }
    }

    fn point(tenant: Option<&str>) -> Read {
        Read::Point { table: "orders".into(), id: "o1".into(), tenant: tenant.map(str::to_string) }
    }

    fn index(tenant: Option<&str>) -> Read {
        let fields = vec!["tenantId".to_string()];
        Read::Index {
            table: "orders".into(),
            range: crate::indexes::bounds(&fields, &json!({"eq": [["tenantId", "B"]]})).unwrap(),
            fields,
            tenant: tenant.map(str::to_string),
        }
    }

    fn equality(tenant: Option<&str>) -> Read {
        let mut equals = serde_json::Map::new();
        equals.insert("status".into(), Value::String("open".into()));
        if let Some(t) = tenant {
            equals.insert("tenantId".into(), Value::String(t.into()));
        }
        Read::Equality { table: "orders".into(), equals }
    }

    fn collection(tenant: &str) -> Read {
        Read::Collection { table: "orders".into(), tenant_id: tenant.into(), field: "tenantId".into() }
    }

    /// Both ways of asking (a read against a change, and through the batch index) agree.
    fn hits(read: &Read, change: &Change) -> bool {
        let direct = overlaps(std::slice::from_ref(read), std::slice::from_ref(change));
        let batch = [(5, vec![change.clone()])];
        let indexed = ChangeIndex::new(&batch).touches(std::slice::from_ref(read), 4);
        assert_eq!(direct, indexed, "{read:?} vs {change:?}");
        direct
    }

    #[test]
    fn a_coarse_change_hits_its_own_tenant_and_reads_with_no_tenant_but_never_another() {
        let a = coarse("orders", "A");
        assert!(hits(&point(Some("A")), &a));
        assert!(!hits(&point(Some("B")), &a));
        assert!(hits(&point(None), &a), "unknown tenant: over-invalidate");
        assert!(hits(&index(Some("A")), &a));
        assert!(!hits(&index(Some("B")), &a));
        assert!(hits(&index(None), &a));
        assert!(hits(&equality(Some("A")), &a));
        assert!(!hits(&equality(Some("B")), &a));
        assert!(hits(&equality(None), &a));
        assert!(hits(&collection("A"), &a));
        assert!(!hits(&collection("B"), &a));
    }

    #[test]
    fn a_coarse_change_only_touches_its_table() {
        let other = coarse("notes", "A");
        for read in [point(Some("A")), index(Some("A")), equality(Some("A")), collection("A")] {
            assert!(!hits(&read, &other), "{read:?}");
        }
    }

    #[test]
    fn a_wildcard_tenant_hits_every_tenant_of_the_table() {
        let all = coarse("orders", "*");
        for read in [point(Some("B")), index(Some("B")), equality(Some("B")), collection("B"), point(None)] {
            assert!(hits(&read, &all), "{read:?}");
        }
        assert!(!hits(&point(Some("B")), &coarse("notes", "*")));
    }

    #[test]
    fn a_global_change_hits_every_document_read_but_not_a_session() {
        let global = coarse("*", "*");
        for read in [point(Some("B")), index(Some("B")), equality(Some("B")), collection("B")] {
            assert!(hits(&read, &global), "{read:?}");
        }
        assert!(!hits(&Read::Session { sid: "s".into() }, &global));
    }

    #[test]
    fn a_table_literally_named_star_is_not_global_without_the_coarse_marker() {
        let plain = Change {
            table: "*".into(),
            id: "x1".into(),
            tenant_id: "A".into(),
            before: None,
            after: Some(json!({"id": "x1", "tenantId": "A"})),
        };
        for read in [point(Some("A")), index(Some("A")), equality(Some("A")), collection("A")] {
            assert!(!hits(&read, &plain), "{read:?}");
        }
        // It is still an ordinary table: a read of table `*` sees its own rows.
        let own = Read::Point { table: "*".into(), id: "x1".into(), tenant: Some("A".into()) };
        assert!(hits(&own, &plain));
        // With the marker it is global again.
        assert!(hits(&point(Some("A")), &coarse("*", "*")));
    }

    #[test]
    fn a_row_hint_is_a_coarse_change_of_its_tenant() {
        let hint = |tenant: &str| Change {
            table: "orders".into(),
            id: "o1".into(),
            tenant_id: tenant.into(),
            before: Some(json!({"$unknown": true})),
            after: None,
        };
        let a = hint("A");
        assert!(is_row_hint(&a) && !is_row_hint(&coarse("orders", "A")));
        // Every read kind of its tenant, whatever the id; nothing of another tenant.
        for read in [point(Some("A")), index(Some("A")), equality(Some("A")), collection("A")] {
            assert!(hits(&read, &a), "{read:?}");
        }
        for read in [point(Some("B")), index(Some("B")), equality(Some("B")), collection("B")] {
            assert!(!hits(&read, &a), "{read:?}");
        }
        // `slim` keeps it as it is.
        assert_eq!(slim(std::slice::from_ref(&a)), vec![a]);
    }

    #[test]
    fn a_coarse_change_is_not_mistaken_for_a_row() {
        // `id: "*"` is a marker, not a row id: a point read of the literal id "*" in another
        // tenant is not hit either.
        let a = coarse("orders", "A");
        let star = Read::Point { table: "orders".into(), id: "*".into(), tenant: Some("B".into()) };
        assert!(!hits(&star, &a));
    }

    #[test]
    fn set_tenant_only_changes_point_and_index_reads() {
        let mut p = point(None);
        p.set_tenant("A");
        assert_eq!(p, point(Some("A")));
        let mut i = index(None);
        i.set_tenant("B");
        assert_eq!(i, index(Some("B")));
        let mut e = equality(None);
        e.set_tenant("A");
        assert_eq!(e, equality(None));
    }
}
