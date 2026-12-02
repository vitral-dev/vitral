use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};

use crate::anno::Read;
use crate::db::{self, Mode, Session};
use crate::isolate::Fail;
use crate::limits::{INDEX_LIMIT_MAX, SEARCH_LIMIT_DEFAULT, VECTOR_LIMIT_DEFAULT};
use crate::registry::{IndexPlan, SearchLanguage, VectorType};

#[derive(sqlx::FromRow)]
struct DataRow {
    data: Value,
}

#[derive(sqlx::FromRow)]
struct VectorRow {
    data: Value,
    distance: f64,
}

pub async fn prepare(pool: &PgPool, plan: &IndexPlan) -> Result<(), String> {
    forget_undeclared(pool, plan).await?;
    if let Some(dimension) = plan.dimension {
        let mismatch = plan.vectors.iter().any(|(_, _, dim)| *dim != dimension);
        if mismatch {
            return Err("the vector declarations do not share a dimension".into());
        }
        ensure_extension(pool).await?;
        ensure_vectors(pool, dimension, plan.vector_type).await?;
        for (table, field, dim) in &plan.vectors {
            let filters = plan.vector_filter_fields(table, field);
            backfill(pool, Kind::Vector(*dim, plan.vector_type), table, field, filters).await?;
        }
    }
    for (table, field, language) in &plan.searches {
        let filters = plan.search_filter_fields(table, field);
        backfill(pool, Kind::Search(*language), table, field, filters).await?;
    }
    Ok(())
}

/// Documents per backfill batch: each batch is a short statement (it fits within
/// `statement_timeout`) and saves its cursor, so an interrupted startup resumes from there.
pub const BACKFILL_BATCH: i64 = 2000;

#[derive(Clone, Copy)]
enum Kind {
    Search(SearchLanguage),
    Vector(i32, VectorType),
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Search(_) => "search",
            Kind::Vector(..) => "vector",
        }
    }

    /// What is stored in `search_backfills.language`: the language of a search, NULL for vectors.
    fn language(self) -> Option<&'static str> {
        match self {
            Kind::Search(language) => Some(language.as_str()),
            Kind::Vector(..) => None,
        }
    }
}

/// A field the scene no longer declares loses its rows and its marker. While it is not declared,
/// writes do not maintain its rows (a patch leaves the old text or vector, a delete leaves the
/// row): if it comes back, it is refilled from scratch from what is in `documents`. Rows first,
/// then the marker: if it is interrupted, the next startup repeats the deletion.
async fn forget_undeclared(pool: &PgPool, plan: &IndexPlan) -> Result<(), String> {
    let e = |err: sqlx::Error| format!("{err} in: search_backfills");
    let marked: Vec<(String, String, String)> =
        sqlx::query_as("SELECT kind, table_name, field FROM search_backfills")
            .fetch_all(pool)
            .await
            .map_err(e)?;
    for (kind, table, field) in marked {
        let declared = match kind.as_str() {
            "search" => plan.searches.iter().any(|(t, f, _)| *t == table && *f == field),
            _ => plan.vectors.iter().any(|(t, f, _)| *t == table && *f == field),
        };
        if declared {
            continue;
        }
        let rows = if kind == "search" { "search_index" } else { "vectors" };
        loop {
            let gone = sqlx::query(&format!(
                "DELETE FROM {rows} WHERE ctid = ANY(ARRAY( \
                   SELECT ctid FROM {rows} WHERE table_name = $1 AND field = $2 LIMIT $3))"
            ))
            .bind(&table)
            .bind(&field)
            .bind(BACKFILL_BATCH * 5)
            .execute(pool)
            .await
            .map_err(e)?
            .rows_affected();
            if gone == 0 {
                break;
            }
        }
        sqlx::query("DELETE FROM search_backfills WHERE kind = $1 AND table_name = $2 AND field = $3")
            .bind(&kind)
            .bind(&table)
            .bind(&field)
            .execute(pool)
            .await
            .map_err(e)?;
    }
    Ok(())
}

/// Fills a field's search or vector index for documents that already existed, in batches of
/// ids in order. As with `index_defs` for indexes, the `done` marker avoids walking the table on
/// every startup: with it, a restart with no changes does not read the documents. Writes from an
/// engine that declares the field maintain its rows.
///
/// Each batch is a transaction: it reads its ids `FOR SHARE` (a concurrent patch or delete of one
/// of them waits for the batch and then changes or deletes its row as usual), writes the missing
/// rows, fixes the `filter` column (and, for a search, a `tsv` in another language) of the rows
/// that were already there, and saves the cursor.
///
/// The marker also stores the `filterFields` and, for a search, the `language` used for the fill.
/// If the scene changes either of them, the fill starts over from the beginning (with the new
/// ones in the marker); if it is interrupted, it resumes from the cursor as long as they stay the
/// same. NULL in the marker (a deployment from before) means no `filterFields` and `spanish`:
/// without either option, a startup does not walk anything again.
async fn backfill(
    pool: &PgPool,
    kind: Kind,
    table: &str,
    field: &str,
    filters: &[String],
) -> Result<(), String> {
    let e = |err: sqlx::Error| format!("{err} in: backfill {} {table}.{field}", kind.name());
    let row: Option<Marker> = sqlx::query_as(
        "SELECT cursor, done, filter_fields, language FROM search_backfills \
         WHERE kind = $1 AND table_name = $2 AND field = $3",
    )
    .bind(kind.name())
    .bind(table)
    .bind(field)
    .fetch_optional(pool)
    .await
    .map_err(e)?;
    let wanted = json!(filters);
    let language = kind.language();
    // NULL in the marker is `spanish`; for vectors the language is not compared.
    let recorded_default = language.map(|_| SearchLanguage::default().as_str());
    let mut cursor = match row {
        Some(marker)
            if marker.filter_fields.as_ref().unwrap_or(&json!([])) == &wanted
                && marker.language.as_deref().or(recorded_default) == language =>
        {
            if marker.done {
                return Ok(());
            }
            marker.cursor
        }
        // Different filterFields or a different language: the existing rows have a different
        // projection or a different `tsv`.
        Some(_) | None => None,
    };
    loop {
        let mut tx = pool.begin().await.map_err(e)?;
        let docs: Vec<Missing> = sqlx::query_as(
            "SELECT id, tenant_id, data FROM documents \
             WHERE table_name = $1 AND ($2::text IS NULL OR id > $2) \
             ORDER BY id LIMIT $3 FOR SHARE",
        )
        .bind(table)
        .bind(&cursor)
        .bind(BACKFILL_BATCH)
        .fetch_all(&mut *tx)
        .await
        .map_err(e)?;
        let done = (docs.len() as i64) < BACKFILL_BATCH;
        if let Some(last) = docs.last() {
            cursor = Some(last.id.clone());
        }
        match kind {
            Kind::Search(language) => {
                fill_search(&mut tx, table, field, language, filters, docs).await.map_err(e)?
            }
            Kind::Vector(dim, vector_type) => {
                fill_vectors(&mut tx, table, field, dim, vector_type, filters, docs)
                    .await
                    .map_err(e)?
            }
        }
        sqlx::query(
            "INSERT INTO search_backfills \
               (kind, table_name, field, cursor, done, filter_fields, language) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (kind, table_name, field) DO UPDATE \
             SET cursor = EXCLUDED.cursor, done = EXCLUDED.done, \
                 filter_fields = EXCLUDED.filter_fields, language = EXCLUDED.language",
        )
        .bind(kind.name())
        .bind(table)
        .bind(field)
        .bind(&cursor)
        .bind(done)
        .bind(&wanted)
        .bind(language)
        .execute(&mut *tx)
        .await
        .map_err(e)?;
        tx.commit().await.map_err(e)?;
        if done {
            return Ok(());
        }
    }
}

/// One search batch. The text comes from `indexed_text`, as in writes: a missing or empty field
/// leaves no row (and any row from before is deleted). An existing row is rewritten only if its
/// `tsv` or its `filter` changed: a `language` change rebuilds the `tsv`, a `filterFields` change
/// rebuilds the projection, and a fill with no changes writes nothing (without `filterFields` both
/// projections are '{}').
async fn fill_search(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    field: &str,
    language: SearchLanguage,
    filters: &[String],
    docs: Vec<Missing>,
) -> Result<(), sqlx::Error> {
    let (mut ids, mut tenants, mut texts, mut empty) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut projections = Vec::new();
    for doc in docs {
        match indexed_text(&doc.data, field) {
            Some(text) => {
                projections.push(filter_projection(&doc.data, filters).to_string());
                ids.push(doc.id);
                tenants.push(doc.tenant_id);
                texts.push(text);
            }
            None => empty.push(doc.id),
        }
    }
    if !empty.is_empty() {
        sqlx::query("DELETE FROM search_index WHERE table_name = $1 AND field = $2 AND id = ANY($3)")
            .bind(table)
            .bind(field)
            .bind(&empty)
            .execute(&mut **tx)
            .await?;
    }
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO search_index (table_name, id, tenant_id, field, tsv, filter) \
         SELECT $1, i, t, $2, to_tsvector($6::regconfig, x), f::jsonb \
         FROM unnest($3::text[], $4::text[], $5::text[], $7::text[]) AS u(i, t, x, f) \
         ON CONFLICT (table_name, id, field) DO UPDATE SET tsv = EXCLUDED.tsv, filter = EXCLUDED.filter \
         WHERE search_index.tsv IS DISTINCT FROM EXCLUDED.tsv \
            OR search_index.filter IS DISTINCT FROM EXCLUDED.filter",
    )
    .bind(table)
    .bind(field)
    .bind(&ids)
    .bind(&tenants)
    .bind(&texts)
    .bind(language.as_str())
    .bind(&projections)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn fill_vectors(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    field: &str,
    dimension: i32,
    vector_type: VectorType,
    filters: &[String],
    docs: Vec<Missing>,
) -> Result<(), sqlx::Error> {
    let (mut ids, mut tenants, mut literals) = (Vec::new(), Vec::new(), Vec::new());
    let mut projections = Vec::new();
    for row in docs {
        let Ok(vector) = require_vector(&row.data, field, dimension, vector_type) else {
            continue;
        };
        literals.push(vector_literal(&vector));
        projections.push(filter_projection(&row.data, filters).to_string());
        ids.push(row.id);
        tenants.push(row.tenant_id);
    }
    if ids.is_empty() {
        return Ok(());
    }
    // A single INSERT per batch (previously one per document, each with its own commit). An
    // existing row does not rewrite `embedding`: only `filter`, and only if it changed.
    let sql = format!(
        "INSERT INTO vectors (table_name, id, tenant_id, field, embedding, filter) \
         SELECT $1, i, t, $2, CAST(l AS public.{}), f::jsonb \
         FROM unnest($3::text[], $4::text[], $5::text[], $6::text[]) AS u(i, t, l, f) \
         ON CONFLICT (table_name, id, field) DO UPDATE SET filter = EXCLUDED.filter \
         WHERE vectors.filter IS DISTINCT FROM EXCLUDED.filter",
        vector_type.as_str()
    );
    sqlx::query(&sql)
        .bind(table)
        .bind(field)
        .bind(&ids)
        .bind(&tenants)
        .bind(&literals)
        .bind(&projections)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// What a write does to a field's row in `search_index` or `vectors`.
#[derive(Debug, PartialEq, Eq)]
enum Sync {
    /// Insert, or the text or vector changed: the whole row is written (with `filter`).
    Full,
    /// Only the `filterFields` projection changed: `UPDATE … SET filter`, without touching `tsv`
    /// or `embedding`.
    Filter,
    /// Nothing the row stores changed: nothing is written.
    Nothing,
}

/// Compares the document before (`None` on insert) with the one after. `same_value` says whether
/// the text or vector the row stores is the same in both.
fn plan_sync(before: Option<&Value>, after: &Value, same_value: bool, filters: &[String]) -> Sync {
    let Some(before) = before else {
        return Sync::Full;
    };
    if !same_value {
        return Sync::Full;
    }
    if filter_projection(before, filters) == filter_projection(after, filters) {
        Sync::Nothing
    } else {
        Sync::Filter
    }
}

/// In the same transaction as the document write: indexes, `search_index` and `vectors`.
/// `before` is the document being replaced (`None` on insert); `after`, the one that remains
/// (`None` on delete). A patch that changes neither a field's text nor its vector does not rewrite
/// `tsv` or `embedding`: if its `filterFields` projection changed it only updates `filter`, and if
/// that did not change either, it leaves the row alone.
pub async fn sync_document(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    tenant: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<(), Fail> {
    sync_inner(tx, session, table, id, tenant, before, after, false)
        .await
        .map(|_| ())
}

/// A full sync (no `before`) of a document the engine did not write, for the external-writes
/// reconciler: an invalid vector (wrong dimension, not numbers, missing) is not an error. Its row
/// in `vectors` is deleted instead, so no stale entry stays, and the field comes back in the list
/// so the caller can count it. Everything else is written as in `sync_document`.
pub async fn sync_document_lenient(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    tenant: &str,
    after: Option<&Value>,
) -> Result<Vec<String>, Fail> {
    sync_inner(tx, session, table, id, tenant, None, after, true).await
}

/// `lenient`: see `sync_document_lenient`. Returns the vector fields that were invalid.
#[allow(clippy::too_many_arguments)]
async fn sync_inner(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    tenant: &str,
    before: Option<&Value>,
    after: Option<&Value>,
    lenient: bool,
) -> Result<Vec<String>, Fail> {
    crate::indexes::sync_document(tx, session, table, id, after).await?;
    let (searches, vectors, vector_type) = {
        let registry = session
            .registry
            .lock()
            .map_err(|_| Fail::Internal("registry lock poisoned".into()))?;
        let (searches, vectors) = registry.fields_for(table);
        let searches: Vec<(String, SearchLanguage, Vec<String>)> = searches
            .into_iter()
            .map(|(field, language)| {
                let filters = registry.search_filter_fields(table, &field);
                (field, language, filters)
            })
            .collect();
        let vectors: Vec<(String, i32, Vec<String>)> = vectors
            .into_iter()
            .map(|(field, dimension)| {
                let filters = registry.vector_filter_fields(table, &field);
                (field, dimension, filters)
            })
            .collect();
        (searches, vectors, registry.vector_type())
    };
    for (field, language, filters) in searches {
        // A missing or empty field leaves no row.
        let Some((doc, text)) = after.and_then(|doc| indexed_text(doc, &field).map(|t| (doc, t)))
        else {
            delete_search(tx, session, table, id, &field).await?;
            continue;
        };
        let same = before.is_some_and(|old| indexed_text(old, &field).as_ref() == Some(&text));
        let filter = filter_projection(doc, &filters);
        match plan_sync(before, doc, same, &filters) {
            Sync::Nothing => {}
            Sync::Filter => {
                let updated =
                    update_filter(tx, session, "search_index", table, id, &field, &filter).await?;
                if !updated {
                    upsert_search(tx, session, table, id, tenant, &field, language, &text, &filter)
                        .await?;
                }
            }
            Sync::Full => {
                upsert_search(tx, session, table, id, tenant, &field, language, &text, &filter)
                    .await?
            }
        }
    }
    let mut invalid = Vec::new();
    for (field, dimension, filters) in vectors {
        let Some(doc) = after else {
            delete_vector(tx, session, table, id, &field).await?;
            continue;
        };
        // Always validated, as before: a document with an invalid vector is not written even if
        // the patch does not touch that field.
        let vector = match require_vector(doc, &field, dimension, vector_type) {
            Ok(vector) => vector,
            Err(Fail::User(_)) if lenient => {
                delete_vector(tx, session, table, id, &field).await?;
                invalid.push(field);
                continue;
            }
            Err(err) => return Err(err),
        };
        let same = before.is_some_and(|old| old.get(&field) == doc.get(&field));
        let filter = filter_projection(doc, &filters);
        match plan_sync(before, doc, same, &filters) {
            Sync::Nothing => {}
            Sync::Filter => {
                let updated =
                    update_filter(tx, session, "vectors", table, id, &field, &filter).await?;
                if !updated {
                    upsert_vector(
                        tx, session, table, id, tenant, &field, &vector, vector_type, &filter,
                    )
                    .await?;
                }
            }
            Sync::Full => {
                upsert_vector(
                    tx, session, table, id, tenant, &field, &vector, vector_type, &filter,
                )
                .await?
            }
        }
    }
    Ok(invalid)
}

/// `UPDATE {rows} SET filter` for one row. `false` if the row was not there (then the caller
/// writes it in full).
async fn update_filter(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    rows: &'static str,
    table: &str,
    id: &str,
    field: &str,
    filter: &Value,
) -> Result<bool, Fail> {
    let updated = sqlx::query(&format!(
        "UPDATE {rows} SET filter = $4 WHERE table_name = $1 AND id = $2 AND field = $3"
    ))
    .bind(table)
    .bind(id)
    .bind(field)
    .bind(sqlx::types::Json(filter))
    .execute(&mut **tx)
    .await
    .map_err(|err| db::map_sql(session, err))?
    .rows_affected();
    Ok(updated > 0)
}

#[allow(clippy::too_many_arguments)]
pub async fn search_text(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: String,
    tenant_id: String,
    field: String,
    text: String,
    limit: Option<i64>,
    filter: Option<Map<String, Value>>,
) -> Result<Value, Fail> {
    require_read(session)?;
    let (language, filter_fields) = {
        let registry = session
            .registry
            .lock()
            .map_err(|_| Fail::Internal("registry lock poisoned".into()))?;
        (
            registry.search_language(&table, &field),
            registry.search_filter_fields(&table, &field),
        )
    };
    let Some(language) = language else {
        return Err(Fail::User("field has no search index".into()));
    };
    let filter = compile_filter(filter.as_ref(), &filter_fields).map_err(Fail::User)?;
    let limit = bound_limit(limit, SEARCH_LIMIT_DEFAULT)?;
    // The `filter` applies to `s.filter`, in the same WHERE: before the `LIMIT`.
    let sql = format!(
        "SELECT d.data \
         FROM search_index s \
         JOIN documents d ON d.table_name = s.table_name AND d.id = s.id \
         WHERE s.table_name = $1 AND s.tenant_id = $2 AND s.field = $3 \
           AND s.tsv @@ websearch_to_tsquery($6::regconfig, $4){} \
         ORDER BY ts_rank(s.tsv, websearch_to_tsquery($6::regconfig, $4)) DESC, s.id ASC \
         LIMIT $5",
        filter.sql("s", 7)
    );
    let query = sqlx::query_as::<_, DataRow>(&sql)
        .bind(&table)
        .bind(&tenant_id)
        .bind(&field)
        .bind(&text)
        .bind(limit)
        .bind(language.as_str());
    let rows = filter
        .bind(query)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| db::map_sql(session, err))?;
    session.reads.push(Read::Collection {
        table,
        tenant_id,
        field,
    });
    Ok(Value::Array(rows.into_iter().map(|row| row.data).collect()))
}

#[allow(clippy::too_many_arguments)]
pub async fn search_vectors(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: String,
    tenant_id: String,
    field: String,
    vector: Vec<f64>,
    limit: Option<i64>,
    filter: Option<Map<String, Value>>,
) -> Result<Value, Fail> {
    require_read(session)?;
    let (dimension, filter_fields, vector_type) = {
        let registry = session
            .registry
            .lock()
            .map_err(|_| Fail::Internal("registry lock poisoned".into()))?;
        (
            registry.vector_dimension(&table, &field),
            registry.vector_filter_fields(&table, &field),
            registry.vector_type(),
        )
    };
    let Some(dimension) = dimension else {
        return Err(Fail::User("field has no vector index".into()));
    };
    if vector.len() != dimension as usize {
        return Err(Fail::User(
            "the vector does not have the declared dimension".into(),
        ));
    }
    if !vector.iter().all(|value| vector_type.fits(*value)) {
        return Err(Fail::User(out_of_range(vector_type)));
    }
    let filter = compile_filter(filter.as_ref(), &filter_fields).map_err(Fail::User)?;
    let limit = bound_limit(limit, VECTOR_LIMIT_DEFAULT)?;
    let path = choose_vector_path(tx, &table, &tenant_id, &field, &filter)
        .await
        .map_err(|err| db::map_sql(session, err))?;
    let rows = vector_rows(
        tx, &table, &tenant_id, &field, &vector, limit, &filter, path, vector_type,
    )
    .await
    .map_err(|err| db::map_sql(session, err))?;
    session.reads.push(Read::Collection {
        table,
        tenant_id,
        field,
    });
    Ok(Value::Array(
        rows.into_iter()
            .map(|(data, distance)| json!({"document": data, "distance": distance}))
            .collect(),
    ))
}

/// Number of candidates (the tenant's rows in that field that pass the `filter`) up to which a
/// vector search is exact: it walks those rows (btree `vectors_tenant` or sequential scan) and
/// sorts them by distance, without the HNSW. The HNSW iterative scan stops at
/// `hnsw.max_scan_tuples` and at `work_mem × hnsw.scan_mem_multiplier` without warning: with
/// pgvector 0.8 and 1M rows, a tenant with 0.1 %, 0.01 % or 0.001 % of the table got 8, 1 and 0
/// of 10 results (spike S0a). With 20 000 candidates the exact path still costs tenths of a
/// second. This needs to be measured again with real data.
pub const VECTOR_EXACT_MAX_ROWS: i64 = 20_000;

/// The other half of the threshold: the exact path also applies up to this fraction of the
/// `vectors` table (`reltuples`) when that is more than [`VECTOR_EXACT_MAX_ROWS`]. Above ~1 % of
/// the table, the HNSW with default settings already filled the limit in the spike.
pub const VECTOR_EXACT_TABLE_SHARE: f64 = 0.02;

/// How a vector search is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorPath {
    /// The distance of every candidate and a total order: returns all there are, up to `limit`.
    Exact,
    /// `Index Scan using vectors_hnsw` with `strict_order` iterative scan; the tenant and the
    /// `filter` are the `Filter` of that same scan, before the `LIMIT`.
    Hnsw,
}

/// Candidate threshold for the exact path, given the row estimate for `vectors`
/// (`reltuples`; -1 or 0 if the table was never analyzed).
pub fn exact_threshold(table_rows: f64) -> i64 {
    let share = if table_rows.is_finite() && table_rows > 0.0 {
        (table_rows * VECTOR_EXACT_TABLE_SHARE) as i64
    } else {
        0
    };
    VECTOR_EXACT_MAX_ROWS.max(share)
}

/// Exact if the candidates do not exceed the threshold. The planner is not trusted: the count
/// stops at threshold + 1, so a large tenant is not counted in full.
pub async fn choose_vector_path(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    tenant_id: &str,
    field: &str,
    filter: &Filter,
) -> Result<VectorPath, sqlx::Error> {
    let table_rows: f64 = sqlx::query_scalar(
        "SELECT coalesce((SELECT reltuples::float8 FROM pg_class \
                          WHERE oid = to_regclass('vectors')), 0)",
    )
    .fetch_one(&mut **tx)
    .await?;
    let threshold = exact_threshold(table_rows);
    let sql = format!(
        "SELECT count(*) FROM ( \
           SELECT 1 FROM vectors v \
           WHERE v.table_name = $1 AND v.tenant_id = $2 AND v.field = $3{} \
           LIMIT $4) c",
        filter.sql("v", 5)
    );
    let query = sqlx::query_as::<_, (i64,)>(&sql)
        .bind(table)
        .bind(tenant_id)
        .bind(field)
        .bind(threshold + 1);
    let (candidates,) = filter.bind(query).fetch_one(&mut **tx).await?;
    Ok(if candidates <= threshold {
        VectorPath::Exact
    } else {
        VectorPath::Hnsw
    })
}

/// The SQL for each path. Parameters: `$1` table, `$2` tenant, `$3` field, `$4` vector, `$5`
/// limit and, from `$6` on, those of the `filter`. The query vector is cast to the column's `type`
/// (`vector` or `halfvec`): with a different type the operator is not the one in the HNSW operator
/// class and the index cannot be used.
pub fn vector_sql(path: VectorPath, filter: &Filter, vector_type: VectorType) -> String {
    let predicate = filter.sql("v", 6);
    let kind = vector_type.as_str();
    match path {
        // `MATERIALIZED` and no `ORDER BY` inside: the HNSW cannot serve the CTE, which computes
        // the distance of every candidate; the outer order is total.
        VectorPath::Exact => format!(
            "WITH c AS MATERIALIZED ( \
               SELECT v.id, \
                      (v.embedding OPERATOR(public.<=>) CAST($4 AS public.{kind}))::float8 AS distance \
               FROM vectors v \
               WHERE v.table_name = $1 AND v.tenant_id = $2 AND v.field = $3{predicate}) \
             SELECT d.data, c.distance \
             FROM c JOIN documents d ON d.table_name = $1 AND d.id = c.id \
             ORDER BY c.distance ASC, c.id ASC \
             LIMIT $5"
        ),
        // The whole predicate is on `v`: it becomes the `Filter` of the `Index Scan using
        // vectors_hnsw` (not a `Join Filter`) and applies before the `LIMIT`.
        VectorPath::Hnsw => format!(
            "SELECT d.data, \
                    (v.embedding OPERATOR(public.<=>) CAST($4 AS public.{kind}))::float8 AS distance \
             FROM vectors v \
             JOIN documents d ON d.table_name = v.table_name AND d.id = v.id \
             WHERE v.table_name = $1 AND v.tenant_id = $2 AND v.field = $3{predicate} \
             ORDER BY distance ASC, v.id ASC \
             LIMIT $5"
        ),
    }
}

/// The `(data, distance)` rows via the given path. `search_vectors` picks it with
/// [`choose_vector_path`]; tests can force it.
#[allow(clippy::too_many_arguments)]
pub async fn vector_rows(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    tenant_id: &str,
    field: &str,
    vector: &[f64],
    limit: i64,
    filter: &Filter,
    path: VectorPath,
    vector_type: VectorType,
) -> Result<Vec<(Value, f64)>, sqlx::Error> {
    prepare_vector_scan(tx, path).await?;
    let sql = vector_sql(path, filter, vector_type);
    let query = sqlx::query_as::<_, VectorRow>(&sql)
        .bind(table)
        .bind(tenant_id)
        .bind(field)
        .bind(vector_literal(vector))
        .bind(limit);
    let rows = filter.bind(query).fetch_all(&mut **tx).await?;
    Ok(rows.into_iter().map(|row| (row.data, row.distance)).collect())
}

/// `EXPLAIN` of a path's SQL with the same parameters (tests and diagnostics).
#[allow(clippy::too_many_arguments)]
pub async fn explain_vector_rows(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    tenant_id: &str,
    field: &str,
    vector: &[f64],
    limit: i64,
    filter: &Filter,
    path: VectorPath,
    vector_type: VectorType,
) -> Result<String, sqlx::Error> {
    prepare_vector_scan(tx, path).await?;
    let sql = format!("EXPLAIN {}", vector_sql(path, filter, vector_type));
    let query = sqlx::query_as::<_, (String,)>(&sql)
        .bind(table)
        .bind(tenant_id)
        .bind(field)
        .bind(vector_literal(vector))
        .bind(limit);
    let lines = filter.bind(query).fetch_all(&mut **tx).await?;
    Ok(lines.into_iter().map(|(line,)| line).collect::<Vec<_>>().join("\n"))
}

async fn prepare_vector_scan(
    tx: &mut Transaction<'_, Postgres>,
    path: VectorPath,
) -> Result<(), sqlx::Error> {
    // The library registers the `hnsw.*` parameters when it loads.
    sqlx::query("SELECT '[0]'::public.vector")
        .execute(&mut **tx)
        .await?;
    if path == VectorPath::Hnsw {
        // The tenant and the `filter` trim what the index returns: the iterative scan continues
        // until the limit is filled, capped by `hnsw.max_scan_tuples` (hence the exact path).
        sqlx::query("SELECT set_config('hnsw.iterative_scan', 'strict_order', true)")
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Keys in a `search`/`vectorSearch` `filter`.
pub const MAX_FILTER_KEYS: usize = 16;
/// Values in a key's list (`OR`).
pub const MAX_FILTER_VALUES: usize = 100;

/// A `filter` validated against the index's `filterFields`. When empty it adds nothing to the SQL.
#[derive(Debug, Default)]
pub struct Filter {
    keys: Vec<FilterKey>,
}

/// One key: it passes if any of its values matches.
#[derive(Debug)]
struct FilterKey {
    /// Strings and booleans, each as the object nested along the path (`{"meta":{"lang":"es"}}`),
    /// for `filter @> …`.
    contains: Vec<String>,
    /// The path (`#>`) and the numbers, which are compared as f64 (same as `where`).
    path: Vec<String>,
    numbers: Vec<f64>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// ` AND (…)` per key on `{alias}.filter`, with parameters starting at `$first`; empty with
    /// no keys. `bind` adds the values in the same order.
    pub fn sql(&self, alias: &str, first: usize) -> String {
        let mut next = first;
        let mut out = String::new();
        for key in &self.keys {
            let mut any = Vec::new();
            if !key.contains.is_empty() {
                any.push(format!("{alias}.filter @> ANY(${next}::text[]::jsonb[])"));
                next += 1;
            }
            if !key.numbers.is_empty() {
                let (p, n) = (next, next + 1);
                any.push(format!(
                    "CASE WHEN jsonb_typeof({alias}.filter #> ${p}::text[]) = 'number' \
                     THEN ({alias}.filter #> ${p}::text[])::float8 END = ANY(${n}::float8[])"
                ));
                next += 2;
            }
            if any.is_empty() {
                // Only strings with `\0`, which jsonb cannot store: nothing matches.
                any.push("false".into());
            }
            out.push_str(&format!(" AND ({})", any.join(" OR ")));
        }
        out
    }

    pub fn bind<'q, O>(
        &'q self,
        mut query: sqlx::query::QueryAs<'q, Postgres, O, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::QueryAs<'q, Postgres, O, sqlx::postgres::PgArguments> {
        for key in &self.keys {
            if !key.contains.is_empty() {
                query = query.bind(&key.contains);
            }
            if !key.numbers.is_empty() {
                query = query.bind(&key.path).bind(&key.numbers);
            }
        }
        query
    }
}

/// What Postgres `#>` takes as an array index (`strtol`): surrounding ASCII whitespace, an
/// optional `+` or `-` and at least one digit (`"0"`, `"-1"`, `"+0"`, `" 1"`).
fn is_array_subscript(segment: &str) -> bool {
    let trimmed = segment.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0B');
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Validates the `filter` of `search`/`vectorSearch` against the index's `filterFields`.
///
/// - Each key is a `filterFields` field or a dotted path inside one (`"meta.lang"` with `meta`
///   declared). Any other key is an error.
/// - The value is a string, a number, a boolean or a non-empty list of them (`OR`). Keys are
///   combined with `AND`.
/// - Strings and booleans: equality via `@>` on the stored projection (an array field does not
///   match a single value, as in `where`). Numbers: equality as f64, as in `where`.
pub fn compile_filter(
    spec: Option<&Map<String, Value>>,
    filter_fields: &[String],
) -> Result<Filter, String> {
    let Some(spec) = spec else {
        return Ok(Filter::default());
    };
    if spec.len() > MAX_FILTER_KEYS {
        return Err(format!("filter allows at most {MAX_FILTER_KEYS} keys"));
    }
    let mut keys = Vec::with_capacity(spec.len());
    for (key, value) in spec {
        let path: Vec<String> = key.split('.').map(str::to_string).collect();
        if path.iter().any(|segment| segment.is_empty() || segment.contains('\0')) {
            return Err(format!("filter: invalid key: {key}"));
        }
        // A path segment after the field that looks like a number: `#>` (numbers) would read it
        // as an array index and `@>` (strings and booleans) as an object key. `where` only walks
        // objects: it is rejected. The first segment is read against the root of the projection,
        // which is always an object, so a field named `"2024"` is still valid.
        if path[1..].iter().any(|segment| is_array_subscript(segment)) {
            return Err(format!(
                "filter: {key}: a path segment after the field cannot be only digits (signed or not)"
            ));
        }
        if !filter_fields.contains(&path[0]) {
            return Err(format!(
                "filter: {} is not in the index's filterFields",
                path[0]
            ));
        }
        let values: Vec<&Value> = match value {
            Value::Array(items) if items.is_empty() => {
                return Err(format!("filter: {key}: empty list"));
            }
            Value::Array(items) if items.len() > MAX_FILTER_VALUES => {
                return Err(format!(
                    "filter: {key}: the list allows at most {MAX_FILTER_VALUES} values"
                ));
            }
            Value::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        let mut compiled = FilterKey {
            contains: Vec::new(),
            path: path.clone(),
            numbers: Vec::new(),
        };
        for item in values {
            match item {
                Value::String(text) if text.contains('\0') => {}
                Value::String(_) | Value::Bool(_) => {
                    compiled.contains.push(nest(&path, item.clone()).to_string())
                }
                Value::Number(number) => match number.as_f64() {
                    Some(n) if n.is_finite() => compiled.numbers.push(n),
                    _ => return Err(format!("filter: {key}: number out of range")),
                },
                _ => {
                    return Err(format!(
                        "filter: {key}: each value must be a string, number or boolean"
                    ));
                }
            }
        }
        keys.push(compiled);
    }
    Ok(Filter { keys })
}

/// `["meta", "lang"]` and `"es"` → `{"meta": {"lang": "es"}}`.
fn nest(path: &[String], leaf: Value) -> Value {
    path.iter().rev().fold(leaf, |inner, segment| {
        let mut map = Map::new();
        map.insert(segment.clone(), inner);
        Value::Object(map)
    })
}

fn require_read(session: &Session) -> Result<(), Fail> {
    if session.mode == Mode::Register {
        return Err(Fail::User("cannot search during registration".into()));
    }
    Ok(())
}

fn bound_limit(limit: Option<i64>, default: i64) -> Result<i64, Fail> {
    let Some(limit) = limit else {
        return Ok(default);
    };
    if limit < 1 {
        return Err(Fail::User("limit is less than 1".into()));
    }
    Ok(limit.min(INDEX_LIMIT_MAX))
}

/// The projection stored in the `filter` column of `vectors` and `search_index`: an object with
/// each `filterFields` field the document has at the top level, with its value as is (an explicit
/// `null` stays `null`; a missing field does not appear). Without `filterFields` it is `{}`, the
/// column default. Used by the backfill and by writes.
pub fn filter_projection(doc: &Value, fields: &[String]) -> Value {
    let mut out = serde_json::Map::new();
    for name in fields {
        if let Some(value) = doc.get(name) {
            out.insert(name.clone(), value.clone());
        }
    }
    Value::Object(out)
}

fn field_text(doc: &Value, field: &str) -> String {
    match doc.get(field) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        _ => String::new(),
    }
}

/// The text to index, or `None` if the field is missing, empty or only whitespace: then it leaves
/// no row in `search_index`.
fn indexed_text(doc: &Value, field: &str) -> Option<String> {
    let text = field_text(doc, field);
    (!text.trim().is_empty()).then_some(text)
}

fn require_vector(
    doc: &Value,
    field: &str,
    dimension: i32,
    vector_type: VectorType,
) -> Result<Vec<f64>, Fail> {
    let Some(value) = doc.get(field) else {
        return Err(Fail::User("the document does not have the vector".into()));
    };
    let Some(items) = value.as_array() else {
        return Err(Fail::User("the vector is not an array".into()));
    };
    if items.len() != dimension as usize {
        return Err(Fail::User(
            "the vector does not have the declared dimension".into(),
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(number) = item.as_f64() else {
            return Err(Fail::User(
                "the vector has a value that is not a number".into(),
            ));
        };
        if !number.is_finite() {
            return Err(Fail::User("the vector has a non-finite value".into()));
        }
        if !vector_type.fits(number) {
            return Err(Fail::User(out_of_range(vector_type)));
        }
        out.push(number);
    }
    Ok(out)
}

/// A value that does not fit the `type` (only happens with `halfvec`, ±65504): a scene error, not
/// an SQL error (and in the backfill that document is skipped; it does not stop the batch).
fn out_of_range(vector_type: VectorType) -> String {
    format!(
        "the vector has a value outside the {} range (±{})",
        vector_type.as_str(),
        VectorType::HALFVEC_MAX
    )
}

fn vector_literal(values: &[f64]) -> String {
    let mut out = String::from("[");
    for (index, number) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&format!("{number}"));
    }
    out.push(']');
    out
}

async fn ensure_extension(pool: &PgPool) -> Result<(), String> {
    for _ in 0..5 {
        match sqlx::query("CREATE EXTENSION IF NOT EXISTS vector")
            .execute(pool)
            .await
        {
            Ok(_) => return Ok(()),
            Err(err) => {
                let message = err.to_string();
                if message.contains("already exists")
                    || message.contains("duplicate key")
                    || message.contains("pg_extension")
                {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    continue;
                }
                return Err(message);
            }
        }
    }
    Ok(())
}

/// Creates the `vectors` table or checks the existing one. The `embedding` column has a single
/// type and a single dimension: if the scene declares a different dimension or `type` than the
/// table's, startup fails with a clear error (the table is not silently rebuilt, nor is the old
/// type kept).
async fn ensure_vectors(
    pool: &PgPool,
    dimension: i32,
    vector_type: VectorType,
) -> Result<(), String> {
    if vector_type == VectorType::Halfvec {
        require_halfvec(pool).await?;
    }
    let existing: Option<(String, i32)> = sqlx::query_as(
        "SELECT t.typname::text, a.atttypmod::int \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type t ON t.oid = a.atttypid \
         WHERE n.nspname = current_schema() \
           AND c.relname = 'vectors' \
           AND a.attname = 'embedding' \
           AND a.attnum > 0 \
           AND NOT a.attisdropped",
    )
    .fetch_optional(pool)
    .await
    .map_err(|err| err.to_string())?;
    if let Some((existing_type, existing)) = existing {
        if existing != dimension {
            return Err(format!("vectors already exists with dimension {existing}"));
        }
        if existing_type != vector_type.as_str() {
            return Err(format!(
                "vectors already exists with type {existing_type} and the scene declares type {}: \
                 changing the type of a vectorIndex is not automatic (with the engine stopped, \
                 DROP TABLE vectors and DELETE FROM search_backfills WHERE kind = 'vector'; the \
                 next startup creates it and fills it in batches)",
                vector_type.as_str()
            ));
        }
    } else {
        let sql = format!(
            "CREATE TABLE vectors ( \
                table_name text not null, \
                id text not null, \
                tenant_id text not null, \
                field text not null, \
                embedding public.{}({dimension}) not null, \
                filter jsonb not null default '{{}}', \
                primary key (table_name, id, field) \
            ) WITH (fillfactor = 50)",
            vector_type.as_str()
        );
        sqlx::query(&sql)
            .execute(pool)
            .await
            .map_err(|err| err.to_string())?;
    }
    upgrade_vectors(pool).await?;
    let hnsw = format!(
        "CREATE INDEX IF NOT EXISTS vectors_hnsw ON vectors USING hnsw (embedding public.{})",
        vector_type.cosine_ops()
    );
    sqlx::query(&hnsw)
        .execute(pool)
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS vectors_tenant ON vectors (table_name, tenant_id, field)",
    )
    .execute(pool)
    .await
    .map_err(|err| err.to_string())?;
    Ok(())
}

/// `halfvec` arrived in pgvector 0.7. The installed extension version is checked (not the one
/// shipped with the binaries): with an older one, startup fails and says how to proceed.
async fn require_halfvec(pool: &PgPool) -> Result<(), String> {
    let version: Option<String> =
        sqlx::query_scalar("SELECT extversion FROM pg_extension WHERE extname = 'vector'")
            .fetch_optional(pool)
            .await
            .map_err(|err| err.to_string())?;
    let version = version.unwrap_or_default();
    if halfvec_supported(&version) {
        return Ok(());
    }
    Err(format!(
        "vectorIndex type halfvec needs pgvector 0.7 or later and the installed extension is \
         {} (upgrade it with ALTER EXTENSION vector UPDATE, or use type vector)",
        if version.is_empty() { "unknown" } else { version.as_str() }
    ))
}

/// Whether a pgvector version (`extversion`, e.g. `0.8.0`) has `halfvec` (0.7 or later).
pub fn halfvec_supported(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>());
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= (0, 7),
        _ => false,
    }
}

/// A `vectors` table from before `filterFields`: it is missing the `filter` column and the
/// `fillfactor` (50: a `filter`-only change fits in the same page, HOT, and does not touch the
/// HNSW; 90 was not enough. The vector lives in TOAST, so the heap grows little). The catalog is
/// checked first: with everything in place, a startup takes no lock. `ADD COLUMN` with a constant
/// default does not rewrite the table, and neither does `SET (fillfactor)`: it applies to new
/// pages and does not rewrite existing ones. Without a `fillfactor`, or with 90 (what this engine
/// used to set), it becomes 50. A different `fillfactor` someone already set by hand is left
/// alone. Existing pages keep their previous fill (~90%) until something rewrites the table
/// (`VACUUM FULL`, which locks it, `pg_repack`, or reinserting the rows): the change is not
/// immediate.
async fn upgrade_vectors(pool: &PgPool) -> Result<(), String> {
    let (has_filter, fillfactor): (bool, Option<String>) = sqlx::query_as(
        "SELECT \
           EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid AND a.attname = 'filter' \
                   AND a.attnum > 0 AND NOT a.attisdropped), \
           (SELECT substr(o, length('fillfactor=') + 1) \
              FROM unnest(coalesce(c.reloptions, '{}'::text[])) o \
             WHERE o LIKE 'fillfactor=%' LIMIT 1) \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relname = 'vectors'",
    )
    .fetch_one(pool)
    .await
    .map_err(|err| format!("{err} in: vectors"))?;
    if !has_filter {
        db::schema_ddl(
            pool,
            "ALTER TABLE vectors ADD COLUMN IF NOT EXISTS filter jsonb not null default '{}'",
        )
        .await?;
    }
    if matches!(fillfactor.as_deref(), None | Some("90")) {
        db::schema_ddl(pool, "ALTER TABLE vectors SET (fillfactor = 50)").await?;
    }
    Ok(())
}

/// A row of `search_backfills`.
#[derive(sqlx::FromRow)]
struct Marker {
    cursor: Option<String>,
    done: bool,
    filter_fields: Option<Value>,
    language: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Missing {
    id: String,
    tenant_id: String,
    data: Value,
}

#[allow(clippy::too_many_arguments)]
async fn upsert_search(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    tenant: &str,
    field: &str,
    language: SearchLanguage,
    text: &str,
    filter: &Value,
) -> Result<(), Fail> {
    sqlx::query(
        "INSERT INTO search_index (table_name, id, tenant_id, field, tsv, filter) \
         VALUES ($1, $2, $3, $4, to_tsvector($6::regconfig, $5), $7) \
         ON CONFLICT (table_name, id, field) \
         DO UPDATE SET tenant_id = EXCLUDED.tenant_id, tsv = EXCLUDED.tsv, \
                       filter = EXCLUDED.filter",
    )
    .bind(table)
    .bind(id)
    .bind(tenant)
    .bind(field)
    .bind(text)
    .bind(language.as_str())
    .bind(sqlx::types::Json(filter))
    .execute(&mut **tx)
    .await
    .map_err(|err| db::map_sql(session, err))?;
    Ok(())
}

async fn delete_search(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    field: &str,
) -> Result<(), Fail> {
    sqlx::query("DELETE FROM search_index WHERE table_name = $1 AND id = $2 AND field = $3")
        .bind(table)
        .bind(id)
        .bind(field)
        .execute(&mut **tx)
        .await
        .map_err(|err| db::map_sql(session, err))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn upsert_vector(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    tenant: &str,
    field: &str,
    vector: &[f64],
    vector_type: VectorType,
    filter: &Value,
) -> Result<(), Fail> {
    let sql = format!(
        "INSERT INTO vectors (table_name, id, tenant_id, field, embedding, filter) \
         VALUES ($1, $2, $3, $4, CAST($5 AS public.{}), $6) \
         ON CONFLICT (table_name, id, field) \
         DO UPDATE SET tenant_id = EXCLUDED.tenant_id, embedding = EXCLUDED.embedding, \
                       filter = EXCLUDED.filter",
        vector_type.as_str()
    );
    sqlx::query(&sql)
        .bind(table)
        .bind(id)
        .bind(tenant)
        .bind(field)
        .bind(vector_literal(vector))
        .bind(sqlx::types::Json(filter))
        .execute(&mut **tx)
        .await
        .map_err(|err| db::map_sql(session, err))?;
    Ok(())
}

async fn delete_vector(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    field: &str,
) -> Result<(), Fail> {
    sqlx::query("DELETE FROM vectors WHERE table_name = $1 AND id = $2 AND field = $3")
        .bind(table)
        .bind(id)
        .bind(field)
        .execute(&mut **tx)
        .await
        .map_err(|err| db::map_sql(session, err))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halfvec_from_pgvector_0_7() {
        for ok in ["0.7.0", "0.7.4", "0.8.0", "0.10.1", "1.0"] {
            assert!(halfvec_supported(ok), "{ok}");
        }
        for old in ["0.6.2", "0.5.1", "", "x.y", "0"] {
            assert!(!halfvec_supported(old), "{old}");
        }
    }

    #[test]
    fn sql_casts_to_column_type() {
        let filter = Filter::default();
        for path in [VectorPath::Exact, VectorPath::Hnsw] {
            let vector = vector_sql(path, &filter, VectorType::Vector);
            assert!(vector.contains("CAST($4 AS public.vector)"), "{vector}");
            assert!(!vector.contains("halfvec"), "{vector}");
            let half = vector_sql(path, &filter, VectorType::Halfvec);
            assert!(half.contains("CAST($4 AS public.halfvec)"), "{half}");
        }
    }

    #[test]
    fn halfvec_rejects_out_of_range_values() {
        let doc = json!({"e": [1.0, 70000.0]});
        assert!(require_vector(&doc, "e", 2, VectorType::Vector).is_ok());
        match require_vector(&doc, "e", 2, VectorType::Halfvec) {
            Err(Fail::User(message)) => assert!(message.contains("halfvec range"), "{message}"),
            Err(_) => panic!("should have been a scene error"),
            Ok(_) => panic!("should have failed"),
        }
        let fits = json!({"e": [-65504.0, 0.5]});
        assert!(matches!(
            require_vector(&fits, "e", 2, VectorType::Halfvec),
            Ok(values) if values == vec![-65504.0, 0.5]
        ));
    }

    #[test]
    fn plan_sync_compares_value_and_projection() {
        let filters = vec!["current".to_string()];
        let before = json!({"current": true, "note": "x"});
        assert_eq!(plan_sync(None, &before, false, &filters), Sync::Full);
        let same = json!({"current": true, "note": "y"});
        assert_eq!(
            plan_sync(Some(&before), &same, true, &filters),
            Sync::Nothing
        );
        let flipped = json!({"current": false, "note": "x"});
        assert_eq!(
            plan_sync(Some(&before), &flipped, true, &filters),
            Sync::Filter
        );
        assert_eq!(
            plan_sync(Some(&before), &flipped, false, &filters),
            Sync::Full
        );
        // Removing the field also changes the projection.
        let gone = json!({"note": "x"});
        assert_eq!(
            plan_sync(Some(&before), &gone, true, &filters),
            Sync::Filter
        );
        // Without filterFields, a patch that does not change the value writes nothing.
        assert_eq!(plan_sync(Some(&before), &flipped, true, &[]), Sync::Nothing);
    }

    fn fields(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn compile(spec: Value, declared: &[&str]) -> Result<Filter, String> {
        compile_filter(spec.as_object(), &fields(declared))
    }

    #[test]
    fn filter_builds_predicate_and_parameters() {
        let filter = compile(
            json!({"current": true, "kind": ["faq", "doc", 2], "meta.lang": "es"}),
            &["current", "kind", "meta"],
        )
        .unwrap();
        // Keys already in alphabetical order: the same order with or without serde_json's
        // `preserve_order`.
        assert_eq!(
            filter.sql("v", 6),
            " AND (v.filter @> ANY($6::text[]::jsonb[])) \
             AND (v.filter @> ANY($7::text[]::jsonb[]) OR CASE WHEN jsonb_typeof(v.filter #> $8::text[]) = 'number' \
             THEN (v.filter #> $8::text[])::float8 END = ANY($9::float8[])) \
             AND (v.filter @> ANY($10::text[]::jsonb[]))"
        );
        assert_eq!(filter.keys[0].contains, vec![r#"{"current":true}"#]);
        assert_eq!(filter.keys[1].contains, vec![r#"{"kind":"faq"}"#, r#"{"kind":"doc"}"#]);
        assert_eq!(filter.keys[1].numbers, vec![2.0]);
        assert_eq!(filter.keys[2].contains, vec![r#"{"meta":{"lang":"es"}}"#]);
        assert!(compile_filter(None, &[]).unwrap().is_empty());
        assert_eq!(Filter::default().sql("v", 6), "");
        // A string with `\0` cannot be stored in jsonb: nothing matches.
        let never = compile(json!({"kind": "a\u{0}b"}), &["kind"]).unwrap();
        assert_eq!(never.sql("s", 6), " AND (false)");
    }

    #[test]
    fn filter_rejects_undeclared_or_non_scalar() {
        let declared = ["current", "meta", "tags"];
        for (spec, expected) in [
            (json!({"kind": "faq"}), "kind is not in the index's filterFields"),
            (json!({"other.kind": "faq"}), "other is not in the index's filterFields"),
            (json!({"meta..lang": "es"}), "invalid key"),
            (json!({".meta": "es"}), "invalid key"),
            (json!({"meta.0": 5}), "only digits"),
            (json!({"tags.0": 5}), "only digits"),
            (json!({"meta.0.lang": "es"}), "only digits"),
            (json!({"meta.lang.12": true}), "only digits"),
            (json!({"tags.-1": 5}), "only digits"),
            (json!({"tags.+0": 5}), "only digits"),
            (json!({"tags. 1": 5}), "only digits"),
            (json!({"tags.1 ": "x"}), "only digits"),
            (json!({"tags.\t-2": true}), "only digits"),
            (json!({"current": null}), "each value"),
            (json!({"current": {"a": 1}}), "each value"),
            (json!({"current": [[true]]}), "each value"),
            (json!({"current": []}), "empty list"),
        ] {
            let err = compile(spec.clone(), &declared).unwrap_err();
            assert!(err.contains(expected), "{spec}: {err}");
        }
        let many: Vec<Value> = (0..=MAX_FILTER_VALUES).map(|i| json!(i)).collect();
        assert!(compile(json!({"current": many}), &declared).is_err());
        let wide: Map<String, Value> =
            (0..=MAX_FILTER_KEYS).map(|i| (format!("meta.k{i}"), json!(1))).collect();
        assert!(compile_filter(Some(&wide), &fields(&declared)).is_err());
        // With no filterFields declared, any key is an error.
        assert!(compile(json!({"current": true}), &[]).is_err());
    }

    #[test]
    fn filter_accepts_digit_field_and_non_index_segments() {
        // The first segment is read against the root (an object): `"2024"` is a key, not an index.
        let year = compile(json!({"2024": 5}), &["2024"]).unwrap();
        assert_eq!(year.keys[0].numbers, vec![5.0]);
        let year = compile(json!({"2024.lang": "es"}), &["2024"]).unwrap();
        assert_eq!(year.keys[0].contains, vec![r#"{"2024":{"lang":"es"}}"#]);
        // Not an index for `#>`: letters, a lone sign, a repeated sign.
        for key in ["tags.1a", "tags.-", "tags.+", "tags.--1", "tags.v2"] {
            let spec = json!({ key: 5 });
            assert!(compile(spec, &["tags"]).is_ok(), "{key}");
        }
    }

    #[test]
    fn exact_threshold_is_max_of_rows_and_share() {
        assert_eq!(exact_threshold(-1.0), VECTOR_EXACT_MAX_ROWS);
        assert_eq!(exact_threshold(0.0), VECTOR_EXACT_MAX_ROWS);
        assert_eq!(exact_threshold(100_000.0), VECTOR_EXACT_MAX_ROWS);
        assert_eq!(exact_threshold(10_000_000.0), 200_000);
        assert_eq!(exact_threshold(f64::NAN), VECTOR_EXACT_MAX_ROWS);
    }

    #[test]
    fn exact_sql_does_not_sort_inside_cte() {
        let filter = compile(json!({"current": true}), &["current"]).unwrap();
        let exact = vector_sql(VectorPath::Exact, &filter, VectorType::Vector);
        assert!(exact.contains("AS MATERIALIZED"), "{exact}");
        let cte = &exact[..exact.find(") SELECT").unwrap()];
        assert!(!cte.contains("ORDER BY"), "{exact}");
        assert!(cte.contains("v.filter @> ANY($6"), "{exact}");
        let hnsw = vector_sql(VectorPath::Hnsw, &filter, VectorType::Vector);
        assert!(hnsw.contains("v.field = $3 AND (v.filter @> ANY($6"), "{hnsw}");
    }
}
