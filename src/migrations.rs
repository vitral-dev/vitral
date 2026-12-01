//! `vitral migrate run <name> [--dry-run]` and `vitral migrate status`.
//! Each batch is an internal mutation `migration:<name>` over ids in order; the cursor (the last
//! id of the batch) is stored in `migrations` after the commit. If it is interrupted, it resumes from there: a batch
//! may be repeated, so the handler must be idempotent.

use serde_json::{Value, json};

use crate::subscribe::Engine;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub processed: i64,
    pub changed: i64,
    pub done: bool,
}

#[derive(sqlx::FromRow)]
struct Row {
    cursor: Option<String>,
    processed: i64,
    changed: i64,
    done: bool,
}

/// Runs until it finishes or until `max_batches` batches have run (for tests and for stopping by hand).
pub async fn run(engine: &Engine, name: &str, dry_run: bool, max_batches: Option<usize>) -> Result<Progress, String> {
    let (table, batch) = engine
        .registry_snapshot()
        .migration(name)
        .ok_or_else(|| format!("undeclared migration: {name}"))?;
    let pool = engine.pool();
    let row: Option<Row> = sqlx::query_as("SELECT cursor, processed, changed, done FROM migrations WHERE name = $1")
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    let (mut cursor, mut processed, mut changed, done) = match (&row, dry_run) {
        // A dry run always starts from zero and saves nothing.
        (_, true) | (None, _) => (None, 0, 0, false),
        (Some(r), false) => (r.cursor.clone(), r.processed, r.changed, r.done),
    };
    if done {
        return Ok(Progress { processed, changed, done: true });
    }
    let mut batches = 0;
    loop {
        if max_batches.is_some_and(|m| batches >= m) {
            return Ok(Progress { processed, changed, done: false });
        }
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM documents WHERE table_name = $1 AND ($2::text IS NULL OR id > $2) ORDER BY id LIMIT $3",
        )
        .bind(&table)
        .bind(&cursor)
        .bind(batch)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        let finished = (ids.len() as i64) < batch;
        if !ids.is_empty() {
            let fname = format!("migration:{name}");
            let args = json!({ "ids": ids, "dryRun": dry_run });
            // In a dry run the transaction is always rolled back, so no writes, jobs or
            // files that the handler creates on its own are left behind either.
            let out = if dry_run {
                engine.internal_dry_run(&fname, &args).await?
            } else {
                engine.internal_mutation(&fname, &args).await?
            };
            processed += ids.len() as i64;
            changed += out.get("changed").and_then(Value::as_i64).unwrap_or(0);
            cursor = ids.last().cloned();
        }
        if !dry_run {
            sqlx::query(
                "INSERT INTO migrations (name, cursor, processed, changed, done, updated_at) VALUES ($1, $2, $3, $4, $5, now()) \
                 ON CONFLICT (name) DO UPDATE SET cursor = EXCLUDED.cursor, processed = EXCLUDED.processed, \
                   changed = EXCLUDED.changed, done = EXCLUDED.done, updated_at = now()",
            )
            .bind(name)
            .bind(&cursor)
            .bind(processed)
            .bind(changed)
            .bind(finished)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
        batches += 1;
        if finished {
            return Ok(Progress { processed, changed, done: true });
        }
    }
}

/// (name, table, processed, changed, done) for each declared migration.
pub async fn status(engine: &Engine) -> Result<Vec<(String, String, Progress)>, String> {
    let mut out = Vec::new();
    for (name, table, _) in engine.registry_snapshot().migrations() {
        let row: Option<Row> = sqlx::query_as("SELECT cursor, processed, changed, done FROM migrations WHERE name = $1")
            .bind(&name)
            .fetch_optional(engine.pool())
            .await
            .map_err(|e| e.to_string())?;
        let p = row
            .map(|r| Progress { processed: r.processed, changed: r.changed, done: r.done })
            .unwrap_or(Progress { processed: 0, changed: 0, done: false });
        out.push((name, table, p));
    }
    Ok(out)
}
