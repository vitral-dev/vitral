//! `vitral export` / `vitral import`: a ZIP with `tables/<table>.jsonl` (one document per
//! line), `files.jsonl` (file manifest, no blobs or tokens), and `meta.json`.
//! Export reads in a single REPEATABLE READ snapshot; `--tenant` limits it to one tenant.
//! Import validates the whole zip before writing and then writes through the
//! mutation path (schema, indexes, search) in batches of `IMPORT_BATCH` documents, each in its
//! own transaction and with its own commit (live subscribers see the progress). It is not atomic: if it
//! is interrupted, the same command with the same zip resumes from `import_progress`.

use std::io::{BufRead, BufReader, Read, Write};

use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};

use crate::db::{self, Session};
use crate::mutate::{self, AfterErr, DirectErr, DirectFut, DirectOut, DirectWork};
use crate::subscribe::Engine;

/// The table name goes into the file name: anything that is not [A-Za-z0-9_-] is escaped.
fn encode(name: &str) -> String {
    name.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn decode(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub tables: Vec<(String, usize)>,
    pub files: usize,
}

pub async fn export(
    engine: &Engine,
    path: &std::path::Path,
    tenant: Option<&str>,
) -> Result<Summary, String> {
    let e = |err: sqlx::Error| err.to_string();
    let mut tx = engine.pool().begin().await.map_err(e)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(e)?;
    let commit: Option<i64> = sqlx::query_scalar("SELECT max(num) FROM commits")
        .fetch_one(&mut *tx)
        .await
        .map_err(e)?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT table_name FROM documents WHERE ($1::text IS NULL OR tenant_id = $1) ORDER BY table_name",
    )
    .bind(tenant)
    .fetch_all(&mut *tx)
    .await
    .map_err(e)?;
    // The engine's `auth_*` tables are not in `documents`, so they are not exported. A document
    // row with a reserved name is not skipped either: the zip would be incomplete. It fails
    // before writing, with the list and the way out. The scope is the export's (`--tenant`).
    let (blocked, tables): (Vec<String>, Vec<String>) = tables
        .into_iter()
        .partition(|name| crate::auth_area::is_reserved_document_table(name));
    if !blocked.is_empty() {
        return Err(crate::auth_area::export_blocked_message(&blocked));
    }
    // Write to a temporary file and rename it at the end: an error does not leave a half-written zip.
    let tmp = path.with_extension("zip.part");
    let out = export_into(&mut tx, &tmp, tenant, commit, tables).await;
    if out.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return out;
    }
    let done = match tx.commit().await {
        Ok(()) => std::fs::rename(&tmp, path).map_err(|err| err.to_string()),
        Err(err) => Err(err.to_string()),
    };
    if let Err(err) = done {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    out
}

async fn export_into(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    path: &std::path::Path,
    tenant: Option<&str>,
    commit: Option<i64>,
    tables: Vec<String>,
) -> Result<Summary, String> {
    use futures_util::TryStreamExt;
    let e = |err: sqlx::Error| err.to_string();
    let file = std::fs::File::create(path).map_err(|err| err.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let z = |err: zip::result::ZipError| err.to_string();
    let io = |err: std::io::Error| err.to_string();
    let mut summary = Summary::default();
    for table in tables {
        zip.start_file(format!("tables/{}.jsonl", encode(&table)), opts)
            .map_err(z)?;
        // Row by row: a large table is not loaded into memory all at once.
        let mut rows = sqlx::query_scalar::<_, Value>(
            "SELECT data FROM documents WHERE table_name = $1 AND ($2::text IS NULL OR tenant_id = $2) ORDER BY id",
        )
        .bind(&table)
        .bind(tenant)
        .fetch(&mut **tx);
        let mut count = 0;
        while let Some(doc) = rows.try_next().await.map_err(e)? {
            writeln!(zip, "{doc}").map_err(io)?;
            count += 1;
        }
        drop(rows);
        summary.tables.push((table, count));
    }
    zip.start_file("files.jsonl", opts).map_err(z)?;
    let files = sqlx::query(
        "SELECT id, tenant_id, status, content_type, byte_size, sha256, created_at::text AS created_at FROM files \
         WHERE status <> 'deleted' AND ($1::text IS NULL OR tenant_id = $1) ORDER BY id",
    )
    .bind(tenant)
    .fetch_all(&mut **tx)
    .await
    .map_err(e)?;
    for r in &files {
        let line = json!({
            "id": r.get::<String, _>("id"),
            "tenantId": r.get::<String, _>("tenant_id"),
            "status": r.get::<String, _>("status"),
            "contentType": r.get::<String, _>("content_type"),
            "byteSize": r.get::<Option<i64>, _>("byte_size"),
            "sha256": r.get::<Option<String>, _>("sha256"),
            "createdAt": r.get::<String, _>("created_at"),
        });
        writeln!(zip, "{line}").map_err(io)?;
    }
    summary.files = files.len();
    zip.start_file("meta.json", opts).map_err(z)?;
    let meta = json!({ "format": 1, "commit": commit, "tenant": tenant, "tables": summary.tables });
    zip.write_all(meta.to_string().as_bytes()).map_err(io)?;
    zip.finish().map_err(z)?;
    Ok(summary)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    /// Fails if an id already exists.
    Append,
    /// Deletes the table (or the tenant's part of it) before writing.
    Replace,
}

/// Documents per transaction when importing: each batch is short, so it neither holds up other
/// writers nor gathers the whole zip in memory.
pub const IMPORT_BATCH: usize = 500;

/// Temporary folder with the zip's tables already decompressed; deleted on drop.
struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn import(
    engine: &Engine,
    path: &std::path::Path,
    only_table: Option<&str>,
    mode: ImportMode,
    tenant: Option<&str>,
) -> Result<Summary, String> {
    let file = std::fs::File::open(path).map_err(|err| err.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|err| err.to_string())?;
    let max_entries = crate::limits::env_usize(
        "VITRAL_IMPORT_MAX_ENTRIES",
        crate::limits::IMPORT_MAX_ENTRIES,
    );
    let max_bytes =
        crate::limits::env_usize("VITRAL_IMPORT_MAX_BYTES", crate::limits::IMPORT_MAX_BYTES)
            as u64;
    if zip.len() > max_entries {
        return Err(format!("the zip has more than {max_entries} entries"));
    }
    // A zip exported with --tenant only has that tenant: a --replace without --tenant must not
    // delete the others, so the default scope is the zip's.
    let meta_tenant: Option<String> = match zip.by_name("meta.json") {
        Ok(mut m) => {
            let mut text = String::new();
            let cap = crate::limits::IMPORT_META_MAX_BYTES;
            let read = (&mut m)
                .take(cap + 1)
                .read_to_string(&mut text)
                .map_err(|err| err.to_string())?;
            if read as u64 > cap {
                return Err("meta.json too large".into());
            }
            let meta: Value =
                serde_json::from_str(&text).map_err(|err| format!("meta.json: {err}"))?;
            meta.get("tenant")
                .and_then(Value::as_str)
                .map(str::to_string)
        }
        Err(zip::result::ZipError::FileNotFound) => None,
        Err(err) => return Err(format!("meta.json: {err}")),
    };
    if let (Some(t), Some(m)) = (tenant, meta_tenant.as_deref())
        && t != m
    {
        return Err(format!("the zip belongs to tenant {m}, not {t}"));
    }
    let tenant = tenant.or(meta_tenant.as_deref());

    // First pass, writing nothing: each table goes to a temporary file (counting what is
    // actually decompressed, not what the zip declares) and every line is validated. A broken
    // document or one from another tenant rejects the whole zip before the first batch.
    let scratch = Scratch(std::env::temp_dir().join(format!("vitral-import-{}", ulid::Ulid::new())));
    std::fs::create_dir_all(&scratch.0).map_err(|err| err.to_string())?;
    let mut budget = max_bytes;
    let mut tables: Vec<(String, std::path::PathBuf, usize)> = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|err| err.to_string())?;
        let Some(stem) = entry
            .name()
            .strip_prefix("tables/")
            .and_then(|n| n.strip_suffix(".jsonl"))
            .map(str::to_string)
        else {
            continue;
        };
        let table =
            decode(&stem).ok_or_else(|| format!("invalid table name in the zip: {stem}"))?;
        if crate::auth_area::is_reserved_document_table(&table) {
            return Err(format!(
                "{}. The whole zip is rejected, even with --table set to another table",
                crate::auth_area::reserved_message(&table)
            ));
        }
        if only_table.is_some_and(|t| t != table) {
            continue;
        }
        let tmp = scratch.0.join(format!("{}.jsonl", tables.len()));
        let mut out = std::fs::File::create(&tmp).map_err(|err| err.to_string())?;
        let read = std::io::copy(&mut (&mut entry).take(budget + 1), &mut out)
            .map_err(|err| err.to_string())?;
        if read > budget {
            return Err(format!("the decompressed zip exceeds {max_bytes} bytes"));
        }
        budget -= read;
        drop(out);
        let mut reader = DocReader::open(&tmp, 0)?;
        while let Some(doc) = reader.next_doc().map_err(|err| format!("{table}: {err}"))? {
            if let Some(t) = tenant
                && doc.get("tenantId").and_then(Value::as_str) != Some(t)
            {
                return Err(format!("{table}: line {}: a document does not belong to tenant {t}", reader.n));
            }
        }
        tables.push((table, tmp, reader.done));
    }
    if let Some(t) = only_table
        && !tables.iter().any(|(name, _, _)| name == t)
    {
        return Err(format!("the zip does not contain table {t}"));
    }

    // Progress lives in `import_progress`, in the same transaction as each batch: if the import
    // is cut off, the same command with the same zip resumes where it left off.
    let key = progress_key(path, only_table, mode, tenant)?;
    let (mut start_table, mut phase, mut start_line, mut after): (i32, String, i64, String) =
        sqlx::query_as(
            "SELECT table_idx, phase, line, after_id FROM import_progress WHERE key = $1",
        )
        .bind(&key)
        .fetch_optional(engine.pool())
        .await
        .map_err(|err| err.to_string())?
        .unwrap_or((0, String::new(), 0, String::new()));
    let replace = mode == ImportMode::Replace;
    let mut summary = Summary::default();
    for (idx, (table, tmp, lines)) in tables.iter().enumerate() {
        summary.tables.push((table.clone(), *lines));
        let idx = idx as i32;
        if idx < start_table {
            continue;
        }
        if idx > start_table {
            (start_table, phase, start_line, after) = (idx, String::new(), 0, String::new());
        }
        let at = Progress { key: &key, idx };
        if replace && phase != "insert" {
            while let Some(id) = batch(engine, table, tenant, Work::Delete(&after), at).await? {
                after = id;
            }
        }
        let mut reader = DocReader::open(tmp, start_line as usize)?;
        loop {
            let docs = reader.next_batch(IMPORT_BATCH)?;
            if docs.is_empty() {
                break;
            }
            batch(engine, table, tenant, Work::Insert(docs, reader.done as i64), at).await?;
        }
    }
    sqlx::query("DELETE FROM import_progress WHERE key = $1")
        .bind(&key)
        .execute(engine.pool())
        .await
        .map_err(|err| err.to_string())?;
    drop(scratch);
    Ok(summary)
}

#[derive(Clone, Copy)]
struct Progress<'a> {
    key: &'a str,
    idx: i32,
}

enum Work<'a> {
    /// Delete the next batch after this id.
    Delete(&'a str),
    /// Insert these documents; once done, the table is up to this line.
    Insert(Vec<Value>, i64),
}

/// One batch in its own transaction: the work, the commit for subscribers, and the progress. If it
/// clashes with another write (serialization), it is repeated. When deleting, it returns the last
/// id, or `None` if nothing was left (and progress moves on to inserting).
async fn batch(
    engine: &Engine,
    table: &str,
    tenant: Option<&str>,
    work: Work<'_>,
    at: Progress<'_>,
) -> Result<Option<String>, String> {
    // Progress is written after `write_commit`: it takes the `import_progress` row with the
    // tenant locks already held, the same order as always.
    let mut job = ImportBatch {
        table,
        tenant,
        work: &work,
        at,
    };
    let registry = engine.registry_handle();
    import_err(
        mutate::commit_direct(engine.pool(), &registry, engine.live_notify(), &mut job).await,
    )
}

struct ImportBatch<'a> {
    table: &'a str,
    tenant: Option<&'a str>,
    work: &'a Work<'a>,
    at: Progress<'a>,
}

impl DirectWork for ImportBatch<'_> {
    type Out = Option<String>;
    type Err = String;

    fn apply<'a>(
        &'a mut self,
        tx: &'a mut Transaction<'_, Postgres>,
        session: &'a mut Session,
    ) -> DirectFut<'a, Result<Self::Out, Self::Err>> {
        let table = self.table;
        let tenant = self.tenant;
        let kind = match self.work {
            Work::Delete(after) => ImportKind::Delete(after),
            Work::Insert(docs, _) => ImportKind::Insert(docs.clone()),
        };
        Box::pin(async move {
            match kind {
                ImportKind::Delete(after) => {
                    db::import_delete_batch(tx, session, table, tenant, after, IMPORT_BATCH as i64)
                        .await
                }
                ImportKind::Insert(docs) => db::import_insert_batch(tx, session, table, docs)
                    .await
                    .map(|()| None),
            }
        })
    }

    fn after<'a>(
        &'a mut self,
        tx: &'a mut Transaction<'_, Postgres>,
        _session: &'a Session,
        value: &'a Self::Out,
    ) -> DirectFut<'a, Result<(), AfterErr>> {
        let (phase, line, after_id) = match (self.work, value) {
            (Work::Delete(_), Some(id)) => ("delete", 0i64, id.clone()),
            (Work::Delete(_), None) => ("insert", 0, String::new()),
            (Work::Insert(_, line), _) => ("insert", *line, String::new()),
        };
        let key = self.at.key.to_string();
        let idx = self.at.idx;
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO import_progress (key, table_idx, phase, line, after_id) \
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (key) DO UPDATE SET \
                 table_idx = excluded.table_idx, phase = excluded.phase, line = excluded.line, \
                 after_id = excluded.after_id, updated_at = now()",
            )
            .bind(&key)
            .bind(idx)
            .bind(phase)
            .bind(line)
            .bind(&after_id)
            .execute(&mut **tx)
            .await
            .map_err(|err| AfterErr::Internal(err.to_string()))?;
            Ok(())
        })
    }
}

enum ImportKind<'a> {
    Delete(&'a str),
    Insert(Vec<Value>),
}

fn import_err<T>(result: Result<DirectOut<T>, DirectErr<String>>) -> Result<T, String> {
    match result {
        Ok(out) => Ok(out.value),
        Err(DirectErr::Apply(message)) => Err(message),
        // The work ran out of retries: its own text is returned, as before.
        Err(DirectErr::ConflictExhausted { apply: Some(message) }) => Err(message),
        Err(DirectErr::ConflictExhausted { apply: None }) => {
            Err("conflict while importing, try again".into())
        }
        Err(DirectErr::Internal(message)) => Err(message),
    }
}

/// Documents from a jsonl file (blank lines do not count), read in batches.
struct DocReader {
    lines: std::io::Lines<BufReader<std::fs::File>>,
    /// Line in the file (for errors).
    n: usize,
    /// Documents already handed out, counting the ones skipped on open.
    done: usize,
}

impl DocReader {
    fn open(path: &std::path::Path, skip: usize) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|err| err.to_string())?;
        let mut reader = DocReader { lines: BufReader::new(file).lines(), n: 0, done: 0 };
        while reader.done < skip {
            if reader.next_line()?.is_none() {
                break;
            }
            reader.done += 1;
        }
        Ok(reader)
    }

    fn next_line(&mut self) -> Result<Option<String>, String> {
        for line in self.lines.by_ref() {
            self.n += 1;
            let line = line.map_err(|err| err.to_string())?;
            if !line.trim().is_empty() {
                return Ok(Some(line));
            }
        }
        Ok(None)
    }

    fn next_doc(&mut self) -> Result<Option<Value>, String> {
        let Some(line) = self.next_line()? else {
            return Ok(None);
        };
        self.done += 1;
        serde_json::from_str(&line)
            .map(Some)
            .map_err(|err| format!("line {}: {err}", self.n))
    }

    fn next_batch(&mut self, max: usize) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        while out.len() < max {
            match self.next_doc()? {
                Some(doc) => out.push(doc),
                None => break,
            }
        }
        Ok(out)
    }
}

/// Identifies the import so it can be resumed: the zip's contents and the options.
fn progress_key(
    path: &std::path::Path,
    only_table: Option<&str>,
    mode: ImportMode,
    tenant: Option<&str>,
) -> Result<String, String> {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    let mut file = std::fs::File::open(path).map_err(|err| err.to_string())?;
    std::io::copy(&mut file, &mut hash).map_err(|err| err.to_string())?;
    hash.update(format!("\0{:?}\0{:?}\0{:?}", only_table, mode, tenant).as_bytes());
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_names_round_trip() {
        for name in ["contacts", "a/b c", "ñandú", "x%y"] {
            assert_eq!(decode(&encode(name)).as_deref(), Some(name));
        }
        assert_eq!(encode("a/b"), "a%2Fb");
    }
}
