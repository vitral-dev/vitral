//! Bytes on disk and metadata in `files`. The scene never receives the path.

use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::io::AsyncWriteExt;

use crate::anno::{self, Change, Read};
use crate::backup::S3;
use crate::db::{self, Session};
use crate::isolate::Fail;
use crate::limits::{MAX_FILE_BYTES, PENDING_FILE_SECS};
use crate::mutate;
use crate::subscribe::Engine;

const FILES_TABLE: &str = "_files";

/// `path` of a file whose bytes live in the bucket: `s3:<key>`.
const S3_PATH: &str = "s3:";
/// Lifetime of the R2 URL that `GET /files/{id}` redirects to: the browser follows it right away.
const S3_REDIRECT_SECS: i64 = 300;
/// Timeouts for one bucket call: listing or deleting, and uploading up to 100 MB. Backups use
/// their own (hours).
const S3_QUICK: std::time::Duration = std::time::Duration::from_secs(30);
const S3_UPLOAD: std::time::Duration = std::time::Duration::from_secs(600);

static STORE: OnceLock<Option<S3>> = OnceLock::new();

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// S3-compatible bucket (R2, MinIO…) for the bytes, from `VITRAL_FILES_S3_*`. Without
/// `VITRAL_FILES_S3_BUCKET`, the bytes go to `FILE_ROOT` as before.
pub fn store_from_env() -> Result<Option<S3>, String> {
    let Some(bucket) = env_var("VITRAL_FILES_S3_BUCKET") else {
        return Ok(None);
    };
    let need = |n: &str| env_var(n).ok_or_else(|| format!("VITRAL_FILES_S3_BUCKET is set but {n} is missing"));
    let endpoint = need("VITRAL_FILES_S3_ENDPOINT")?.trim_end_matches('/').to_string();
    if !endpoint.starts_with("https://") && !endpoint.starts_with("http://") {
        return Err("VITRAL_FILES_S3_ENDPOINT: expected an http(s):// URL".into());
    }
    let mut prefix = env_var("VITRAL_FILES_S3_PREFIX")
        .unwrap_or_else(|| "files/".into())
        .trim_start_matches('/')
        .to_string();
    if !prefix.is_empty() && !prefix.ends_with('/') {
        prefix.push('/');
    }
    Ok(Some(S3 {
        endpoint,
        bucket,
        region: env_var("VITRAL_FILES_S3_REGION").unwrap_or_else(|| "auto".into()),
        prefix,
        access_key: need("VITRAL_FILES_S3_ACCESS_KEY_ID")?,
        secret_key: need("VITRAL_FILES_S3_SECRET_ACCESS_KEY")?,
    }))
}

/// Reads the configuration once at startup: if it is invalid, the engine does not start.
pub fn init_store() -> Result<(), String> {
    let store = store_from_env()?;
    let _ = STORE.set(store);
    Ok(())
}

fn s3_store() -> Option<&'static S3> {
    STORE
        .get_or_init(|| store_from_env().ok().flatten())
        .as_ref()
}

/// Deletes everything under `file_id` in the bucket (`<prefix><id>/…`): the attempt that was kept
/// and any that failed before being recorded.
async fn delete_remote(s3: &S3, file_id: &str) -> Result<(), String> {
    if !valid_id(file_id) {
        return Ok(());
    }
    let prefix = format!("{}{file_id}/", s3.prefix);
    let mut token: Option<String> = None;
    loop {
        let mut q = vec![
            ("list-type".to_string(), "2".to_string()),
            ("prefix".to_string(), prefix.clone()),
        ];
        if let Some(t) = &token {
            q.push(("continuation-token".to_string(), t.clone()));
        }
        let text = crate::backup::s3_request_for(s3, "GET", "", &q, None, S3_QUICK)
            .await?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        for key in crate::backup::xml_values(&text, "Key") {
            if key.starts_with(&prefix) {
                crate::backup::s3_request_for(s3, "DELETE", &key, &[], None, S3_QUICK).await?;
            }
        }
        token = crate::backup::xml_values(&text, "NextContinuationToken")
            .into_iter()
            .next();
        if token.is_none()
            || crate::backup::xml_values(&text, "IsTruncated")
                .first()
                .map(String::as_str)
                != Some("true")
        {
            break;
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct FileRow {
    id: String,
    tenant_id: String,
    status: String,
    content_type: String,
    byte_size: Option<i64>,
    sha256: Option<String>,
    path: Option<String>,
    token_hash: Option<String>,
}

#[derive(sqlx::FromRow)]
struct SweepRow {
    id: String,
    status: String,
    created_at: DateTime<Utc>,
    path: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RemovedRow {
    id: String,
    tenant_id: String,
    path: Option<String>,
}

pub async fn storage_get(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    file_id: String,
    tenant: Option<String>,
) -> Result<Value, Fail> {
    let row = sqlx::query_as::<_, FileRow>(
        "SELECT id, tenant_id, status, content_type, byte_size, sha256, path, token_hash \
         FROM files WHERE id = $1",
    )
    .bind(&file_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| db::map_sql(session, err))?;
    let tenant_hint = row
        .as_ref()
        .map(|r| r.tenant_id.clone())
        .or_else(|| tenant.clone());
    session.read(
        Read::Point {
            table: FILES_TABLE.to_string(),
            id: file_id,
            tenant: None,
        },
        tenant_hint.as_deref(),
    );
    match row {
        Some(row) if row.status != "deleted" && db::in_tenant(&tenant, &row.tenant_id) => {
            Ok(meta_value(&row))
        }
        _ => Ok(Value::Null),
    }
}

pub async fn storage_reserve(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    tenant_id: String,
    content_type: String,
) -> Result<Value, Fail> {
    db::require_mutation(session)?;
    if !valid_label(&tenant_id) {
        return Err(Fail::User("invalid tenantId".into()));
    }
    if !valid_content_type(&content_type) {
        return Err(Fail::User("invalid contentType".into()));
    }
    if let Err(limited) = crate::quota::storage_check(&tenant_id) {
        let message = limited.message.clone();
        session.limited = Some(limited);
        return Err(Fail::User(message));
    }
    let file_id = ulid::Ulid::new().to_string();
    let token = new_token();
    let hash = token_hash(&token);
    sqlx::query(
        "INSERT INTO files (id, tenant_id, status, content_type, token_hash) \
         VALUES ($1, $2, 'pending', $3, $4)",
    )
    .bind(&file_id)
    .bind(&tenant_id)
    .bind(&content_type)
    .bind(&hash)
    .execute(&mut **tx)
    .await
    .map_err(|err| db::map_sql(session, err))?;
    Ok(json!({ "fileId": file_id, "token": token }))
}

pub async fn storage_delete(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    file_id: String,
    tenant: Option<String>,
) -> Result<Value, Fail> {
    db::require_mutation(session)?;
    let row = sqlx::query_as::<_, FileRow>(
        "SELECT id, tenant_id, status, content_type, byte_size, sha256, path, token_hash \
         FROM files WHERE id = $1 FOR UPDATE",
    )
    .bind(&file_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| db::map_sql(session, err))?;
    let Some(row) = row.filter(|row| db::in_tenant(&tenant, &row.tenant_id)) else {
        return Err(Fail::User("does not exist".into()));
    };
    if row.status == "deleted" {
        return Ok(Value::Null);
    }
    sqlx::query("UPDATE files SET status = 'deleted', token_hash = NULL WHERE id = $1")
        .bind(&file_id)
        .execute(&mut **tx)
        .await
        .map_err(|err| db::map_sql(session, err))?;
    anno::record_change(
        &mut session.changes,
        FILES_TABLE,
        &file_id,
        &row.tenant_id,
        Some(meta_value(&row)),
        None,
    );
    Ok(Value::Null)
}

/// Deletes expired pending files and `deleted` files, along with their bytes.
/// The server calls it every hour.
pub async fn sweep(pool: &PgPool, root: &Path) -> Result<(), String> {
    let cutoff = Utc::now() - ChronoDuration::seconds(PENDING_FILE_SECS);
    let store = s3_store();
    if store.is_some() {
        expire_pending(pool, cutoff).await?;
    }
    let rows: Vec<SweepRow> = sqlx::query_as(
        "SELECT id, status, created_at, path FROM files \
         WHERE status = 'deleted' OR status = 'pending'",
    )
    .fetch_all(pool)
    .await
    .map_err(|err| err.to_string())?;
    let due: Vec<SweepRow> = rows
        .into_iter()
        .filter(|row| {
            row.status == "deleted" || (row.status == "pending" && row.created_at < cutoff)
        })
        .collect();
    // With a bucket, the remote object is deleted first and only then the row: if R2 fails, the row
    // stays and the next sweep tries again. The other way round, the object would be left behind
    // forever. Only rows already `deleted` are touched (`expire_pending` marked the expired pending
    // ones): a `deleted` row can no longer become `ready`, so the bytes of an upload that finished
    // at the same moment are never deleted. Rows with bytes on disk do not touch the bucket; a row
    // without `path` does, in case an upload attempt failed before being recorded.
    let mut ids = Vec::with_capacity(due.len());
    let mut remote_calls = 0usize;
    for row in due {
        if let Some(s3) = store {
            if row.status != "deleted" {
                continue;
            }
            if row.path.as_deref().is_none_or(|p| p.starts_with(S3_PATH)) {
                if remote_calls >= SWEEP_REMOTE_MAX {
                    continue;
                }
                remote_calls += 1;
                if let Err(err) = delete_remote(s3, &row.id).await {
                    eprintln!(
                        "files: could not delete {} from the bucket; will retry on the next sweep: {err}",
                        row.id
                    );
                    continue;
                }
            }
        }
        ids.push(row.id);
    }
    if ids.is_empty() {
        return Ok(());
    }

    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    mutate::validate(&mut tx, "", &[], &crate::anno::Scope::All)
        .await
        .map_err(step_err)?;
    let mut changes = Vec::new();
    let mut removed = Vec::new();
    for id in ids {
        let row = sqlx::query_as::<_, RemovedRow>(
            "DELETE FROM files \
             WHERE id = $1 AND (status = 'deleted' OR (status = 'pending' AND created_at < $2)) \
             RETURNING id, tenant_id, path",
        )
        .bind(&id)
        .bind(cutoff)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
        if let Some(row) = row {
            changes.push(Change {
                table: FILES_TABLE.to_string(),
                id: row.id.clone(),
                tenant_id: row.tenant_id,
                before: None,
                after: None,
            });
            removed.push((row.id, row.path));
        }
    }
    if !changes.is_empty() {
        mutate::write_commit(&mut tx, &changes)
            .await
            .map_err(step_err)?;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    for (id, path) in removed {
        remove_bytes(root, &id, path.as_deref());
    }
    Ok(())
}

/// Bucket files deleted per sweep: with R2 down, each one can take a full call timeout.
/// Whatever does not fit is left for the next sweep.
const SWEEP_REMOTE_MAX: usize = 500;

/// With a bucket: expired pending reservations move to `deleted` in their own transaction before
/// the bucket is touched. An upload that finishes at the same moment sees `deleted` in `publish_row`
/// and answers with a conflict; if it finished earlier, the `UPDATE` no longer finds it.
async fn expire_pending(pool: &PgPool, cutoff: DateTime<Utc>) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    mutate::validate(&mut tx, "", &[], &crate::anno::Scope::All)
        .await
        .map_err(step_err)?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "UPDATE files SET status = 'deleted', token_hash = NULL \
         WHERE status = 'pending' AND created_at < $1 RETURNING id, tenant_id",
    )
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    if rows.is_empty() {
        let _ = tx.rollback().await;
        return Ok(());
    }
    let changes: Vec<Change> = rows
        .into_iter()
        .map(|(id, tenant_id)| Change {
            table: FILES_TABLE.to_string(),
            id,
            tenant_id,
            before: None,
            after: None,
        })
        .collect();
    mutate::write_commit(&mut tx, &changes)
        .await
        .map_err(step_err)?;
    tx.commit().await.map_err(|err| err.to_string())
}

/// Default lifetime of a signed URL, and its maximum.
const URL_TTL_SECS: i64 = 3600;
const URL_TTL_MAX_SECS: i64 = 7 * 24 * 3600;
/// The expiry is rounded to this window, so the same query returns the same URL for a while and
/// the subscription does not change on every run.
const URL_BUCKET_SECS: i64 = 300;
const SECRET_NAME: &str = "files_url";
/// Types shown inline in the browser. Everything else downloads as an attachment.
const INLINE_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "text/plain",
    "audio/mpeg",
    "audio/ogg",
    "video/mp4",
    "video/webm",
];

/// Creates the signing secret once per database. All replicas share it.
pub(crate) async fn ensure_secret(pool: &PgPool) -> Result<(), String> {
    sqlx::query("INSERT INTO server_secrets (name, value) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(SECRET_NAME)
        .bind(new_token())
        .execute(pool)
        .await
        .map_err(|_| "could not create the files secret".to_string())?;
    Ok(())
}

async fn load_secret<'e, E: sqlx::PgExecutor<'e>>(exec: E) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT value FROM server_secrets WHERE name = $1")
        .bind(SECRET_NAME)
        .fetch_one(exec)
        .await
}

/// Hex HMAC-SHA256 (RFC 2104) over `id\nexp`.
fn sign(secret: &str, file_id: &str, exp: i64) -> String {
    const BLOCK: usize = 64;
    let mut key = secret.as_bytes().to_vec();
    if key.len() > BLOCK {
        key = Sha256::digest(&key).to_vec();
    }
    key.resize(BLOCK, 0);
    let ipad: Vec<u8> = key.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = key.iter().map(|b| b ^ 0x5c).collect();
    let inner = Sha256::new()
        .chain_update(&ipad)
        .chain_update(format!("{file_id}\n{exp}").as_bytes())
        .finalize();
    hex_encode(
        &Sha256::new()
            .chain_update(&opad)
            .chain_update(inner)
            .finalize(),
    )
}

fn signed_path(secret: &str, file_id: &str, exp: i64) -> String {
    format!(
        "/files/{file_id}?exp={exp}&sig={}",
        sign(secret, file_id, exp)
    )
}

fn url_exp(now: i64, ttl: Option<i64>) -> Result<i64, String> {
    let ttl = ttl.unwrap_or(URL_TTL_SECS);
    if !(1..=URL_TTL_MAX_SECS).contains(&ttl) {
        return Err(format!("expiresInSecs must be between 1 and {URL_TTL_MAX_SECS}"));
    }
    // At least `ttl` from now, rounded up to the window.
    let at = now + ttl;
    Ok((at + URL_BUCKET_SECS - 1) / URL_BUCKET_SECS * URL_BUCKET_SECS)
}

/// Signed URL for a test or a tool (same signature as `ctx.storage.getUrl`).
pub async fn signed_url(pool: &PgPool, file_id: &str, ttl_secs: i64) -> Result<String, String> {
    let secret = load_secret(pool)
        .await
        .map_err(|_| "no secret".to_string())?;
    let exp = url_exp(Utc::now().timestamp(), Some(ttl_secs))?;
    Ok(signed_path(&secret, file_id, exp))
}

/// Signs with a given expiry (for expired URL tests).
#[doc(hidden)]
pub async fn signed_url_at(pool: &PgPool, file_id: &str, exp: i64) -> Result<String, String> {
    let secret = load_secret(pool)
        .await
        .map_err(|_| "no secret".to_string())?;
    Ok(signed_path(&secret, file_id, exp))
}

pub async fn storage_url(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    file_id: String,
    tenant: Option<String>,
    ttl_secs: Option<i64>,
) -> Result<Value, Fail> {
    let meta = storage_get(tx, session, file_id.clone(), tenant).await?;
    if meta.get("status").and_then(Value::as_str) != Some("ready") {
        return Ok(Value::Null);
    }
    let exp = url_exp(Utc::now().timestamp(), ttl_secs).map_err(Fail::User)?;
    let secret = load_secret(&mut **tx)
        .await
        .map_err(|err| db::map_sql(session, err))?;
    Ok(Value::String(signed_path(&secret, &file_id, exp)))
}

#[derive(Deserialize)]
pub(crate) struct SignedQuery {
    exp: Option<i64>,
    sig: Option<String>,
}

pub(crate) async fn download(
    State(engine): State<std::sync::Arc<Engine>>,
    UrlPath(file_id): UrlPath<String>,
    Query(query): Query<SignedQuery>,
) -> Response {
    // Without a valid signature it is a 404, same as an id that does not exist: the two are indistinguishable.
    let (Some(exp), Some(sig)) = (query.exp, query.sig) else {
        return text(StatusCode::NOT_FOUND, "does not exist");
    };
    if !valid_id(&file_id) || exp < Utc::now().timestamp() {
        return text(StatusCode::NOT_FOUND, "does not exist");
    }
    let secret = match load_secret(engine.pool()).await {
        Ok(secret) => secret,
        Err(_) => return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    if !hash_eq(&sign(&secret, &file_id, exp), &sig) {
        return text(StatusCode::NOT_FOUND, "does not exist");
    }
    let row = match sqlx::query_as::<_, FileRow>(
        "SELECT id, tenant_id, status, content_type, byte_size, sha256, path, token_hash \
         FROM files WHERE id = $1",
    )
    .bind(&file_id)
    .fetch_optional(engine.pool())
    .await
    {
        Ok(row) => row,
        Err(_) => return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    let Some(row) = row.filter(|row| row.status == "ready") else {
        return text(StatusCode::NOT_FOUND, "does not exist");
    };
    if let Some(key) = row.path.as_deref().and_then(|p| p.strip_prefix(S3_PATH)) {
        return redirect_remote(&row, &file_id, key, exp);
    }
    let Some(path) = row
        .path
        .as_deref()
        .and_then(|rel| safe_relative(engine.file_root(), rel))
    else {
        return text(StatusCode::NOT_FOUND, "does not exist");
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => return text(StatusCode::NOT_FOUND, "does not exist"),
    };
    let len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(_) => return text(StatusCode::NOT_FOUND, "does not exist"),
    };
    if file_exceeds_cap(row.byte_size, len) {
        return text(StatusCode::PAYLOAD_TOO_LARGE, "the file exceeds the size limit");
    }
    let (content_type, disposition) = serve_as(&row.content_type, &file_id);
    // Sent in chunks: the whole file is never loaded into memory.
    let stream = futures_util::stream::unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(buf), file))
            }
            Err(err) => Some((Err(err), file)),
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; sandbox",
        )
        .header(header::CACHE_CONTROL, "private, max-age=300")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| text(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
}

/// The bytes come from the bucket, not the engine: a 302 to a short-lived presigned URL, with the
/// same type and disposition that would be sent from disk.
fn redirect_remote(row: &FileRow, file_id: &str, key: &str, exp: i64) -> Response {
    let Some(s3) = s3_store() else {
        eprintln!("files: {file_id} is in the bucket but VITRAL_FILES_S3_BUCKET is not set");
        return text(StatusCode::NOT_FOUND, "does not exist");
    };
    if file_exceeds_cap(row.byte_size, 0) {
        return text(StatusCode::PAYLOAD_TOO_LARGE, "the file exceeds the size limit");
    }
    let (content_type, disposition) = serve_as(&row.content_type, file_id);
    let extra = [
        (
            "response-content-type".to_string(),
            content_type.to_str().unwrap_or("application/octet-stream").to_string(),
        ),
        (
            "response-content-disposition".to_string(),
            disposition.to_str().unwrap_or("attachment").to_string(),
        ),
        ("response-cache-control".to_string(), "private, max-age=300".to_string()),
    ];
    let ttl = (exp - Utc::now().timestamp()).clamp(1, S3_REDIRECT_SECS);
    let url = match crate::backup::presign_get(s3, key, ttl, &extra) {
        Ok(url) => url,
        Err(_) => return text(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    };
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, url)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Body::empty())
        .unwrap_or_else(|_| text(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
}

/// Response type and disposition. Anything not in `INLINE_TYPES` (html, svg, js, …)
/// downloads as an attachment with `application/octet-stream`, so the browser does not run it.
fn serve_as(stored: &str, file_id: &str) -> (HeaderValue, HeaderValue) {
    let base = stored
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let attachment = HeaderValue::from_str(&format!("attachment; filename=\"{file_id}\""))
        .unwrap_or(HeaderValue::from_static("attachment"));
    if INLINE_TYPES.contains(&base.as_str()) {
        let ct = HeaderValue::from_str(&base)
            .unwrap_or(HeaderValue::from_static("application/octet-stream"));
        (ct, HeaderValue::from_static("inline"))
    } else {
        (
            HeaderValue::from_static("application/octet-stream"),
            attachment,
        )
    }
}

pub(crate) async fn upload(
    State(engine): State<std::sync::Arc<Engine>>,
    UrlPath(file_id): UrlPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !valid_id(&file_id) {
        return text(StatusCode::NOT_FOUND, "does not exist");
    }
    let Some(token) = bearer(&headers) else {
        return text(StatusCode::UNAUTHORIZED, "token is required");
    };
    if content_length_over(&headers) {
        return text(StatusCode::PAYLOAD_TOO_LARGE, "exceeds 100 MB");
    }
    match peek(engine.pool(), &file_id, &token).await {
        Ok(Peek::Missing) => return text(StatusCode::NOT_FOUND, "does not exist"),
        Ok(Peek::NotPending) => return text(StatusCode::CONFLICT, "already uploaded"),
        Ok(Peek::BadToken) => return text(StatusCode::UNAUTHORIZED, "invalid token"),
        Ok(Peek::Open) => {}
        Err(message) => return internal(&file_id, &message),
    }
    let staged = match write_temp(engine.file_root(), &file_id, body).await {
        Ok(staged) => staged,
        Err(UploadFail::TooLarge) => return text(StatusCode::PAYLOAD_TOO_LARGE, "exceeds 100 MB"),
        Err(UploadFail::Message(message) | UploadFail::Unknown(message)) => {
            return internal(&file_id, &message);
        }
        Err(UploadFail::Conflict) => return text(StatusCode::CONFLICT, "already uploaded"),
        Err(UploadFail::Unauthorized) => return text(StatusCode::UNAUTHORIZED, "invalid token"),
        Err(UploadFail::Missing) => return text(StatusCode::NOT_FOUND, "does not exist"),
    };
    match publish(engine.pool(), engine.file_root(), &file_id, &token, &staged).await {
        Ok(()) => {
            engine.live_notify().sequence_soon();
            text(StatusCode::CREATED, "uploaded")
        }
        Err(UploadFail::Conflict) => text(StatusCode::CONFLICT, "already uploaded"),
        Err(UploadFail::Unauthorized) => text(StatusCode::UNAUTHORIZED, "invalid token"),
        Err(UploadFail::Missing) => text(StatusCode::NOT_FOUND, "does not exist"),
        Err(UploadFail::TooLarge) => text(StatusCode::PAYLOAD_TOO_LARGE, "exceeds 100 MB"),
        Err(UploadFail::Message(message) | UploadFail::Unknown(message)) => {
            internal(&file_id, &message)
        }
    }
}

/// An upload 500 only says `internal error`. The details (sqlx text, disk paths) go to
/// stderr: they are not meant for the uploader.
fn internal(file_id: &str, detail: &str) -> Response {
    eprintln!("files: upload of {file_id} failed: {detail}");
    text(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

enum Peek {
    Missing,
    NotPending,
    BadToken,
    Open,
}

async fn peek(pool: &PgPool, file_id: &str, token: &str) -> Result<Peek, String> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, token_hash FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_optional(pool)
            .await
            .map_err(|err| err.to_string())?;
    let Some((status, token_hash_stored)) = row else {
        return Ok(Peek::Missing);
    };
    if status != "pending" {
        return Ok(Peek::NotPending);
    }
    let Some(stored) = token_hash_stored else {
        return Ok(Peek::BadToken);
    };
    if hash_eq(&stored, &token_hash(token)) {
        Ok(Peek::Open)
    } else {
        Ok(Peek::BadToken)
    }
}

struct Staged {
    path: PathBuf,
    byte_size: i64,
    sha256: String,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

enum UploadFail {
    TooLarge,
    Conflict,
    Unauthorized,
    Missing,
    Message(String),
    /// The `COMMIT` failed and it is unknown whether it went through: what is already in the bucket
    /// is not deleted. If it did not, the row stays `pending` and the sweep cleans it up once it expires.
    Unknown(String),
}

async fn write_temp(root: &Path, file_id: &str, body: Body) -> Result<Staged, UploadFail> {
    let incoming = root.join("incoming");
    tokio::fs::create_dir_all(&incoming)
        .await
        .map_err(|err| UploadFail::Message(err.to_string()))?;
    let path = incoming.join(format!("{file_id}.{}.part", ulid::Ulid::new()));
    let mut file = tokio::fs::File::create(&path)
        .await
        .map_err(|err| UploadFail::Message(err.to_string()))?;
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| UploadFail::Message(err.to_string()))?;
        let next = size + chunk.len() as u64;
        if next > MAX_FILE_BYTES {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            return Err(UploadFail::TooLarge);
        }
        file.write_all(&chunk)
            .await
            .map_err(|err| UploadFail::Message(err.to_string()))?;
        hasher.update(&chunk);
        size = next;
    }
    file.flush()
        .await
        .map_err(|err| UploadFail::Message(err.to_string()))?;
    drop(file);
    Ok(Staged {
        path,
        byte_size: i64::try_from(size).unwrap_or(i64::MAX),
        sha256: hex_encode(&hasher.finalize()),
    })
}

/// Where the bytes of an upload attempt ended up, so it can be recorded or undone.
enum Placed {
    Local(PathBuf),
    Remote(&'static S3, String),
}

impl Placed {
    fn rel(&self, file_id: &str) -> String {
        match self {
            Placed::Local(_) => format!("blobs/{file_id}"),
            Placed::Remote(_, key) => format!("{S3_PATH}{key}"),
        }
    }

    async fn discard(&self) {
        match self {
            Placed::Local(path) => {
                let _ = tokio::fs::remove_file(path).await;
            }
            Placed::Remote(s3, key) => {
                if let Err(err) = crate::backup::s3_request_for(s3, "DELETE", key, &[], None, S3_QUICK).await {
                    eprintln!("files: could not delete {key} from the bucket: {err}");
                }
            }
        }
    }
}

async fn publish(
    pool: &PgPool,
    root: &Path,
    file_id: &str,
    token: &str,
    staged: &Staged,
) -> Result<(), UploadFail> {
    // With a bucket, the PUT happens before the transaction opens, so a 100 MB upload does not keep
    // a row locked while it is in flight. Each attempt uses its own key (`<id>/<ulid>`): if two race,
    // the loser deletes its own object and not the winner's.
    let remote = match s3_store() {
        Some(s3) => {
            let key = format!("{}{file_id}/{}", s3.prefix, ulid::Ulid::new());
            let size = u64::try_from(staged.byte_size).unwrap_or(0);
            crate::backup::s3_request_for(
                s3,
                "PUT",
                &key,
                &[],
                Some((&staged.path, size, &staged.sha256)),
                S3_UPLOAD,
            )
            .await
            .map_err(|err| {
                // The details (host, bucket, S3 response) go to the log, not to the client.
                eprintln!("files: could not upload {file_id} to the bucket: {err}");
                UploadFail::Message("internal error".into())
            })?;
            Some(Placed::Remote(s3, key))
        }
        None => None,
    };
    let result = publish_row(pool, root, file_id, token, staged, remote.as_ref()).await;
    match result {
        Err(UploadFail::Unknown(message)) => Err(UploadFail::Message(message)),
        Err(fail) => {
            if let Some(placed) = &remote {
                placed.discard().await;
            }
            Err(fail)
        }
        Ok(()) => Ok(()),
    }
}

async fn publish_row(
    pool: &PgPool,
    root: &Path,
    file_id: &str,
    token: &str,
    staged: &Staged,
    remote: Option<&Placed>,
) -> Result<(), UploadFail> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| UploadFail::Message(err.to_string()))?;
    if let Err(err) = mutate::validate(&mut tx, "", &[], &crate::anno::Scope::All).await {
        let _ = tx.rollback().await;
        return Err(UploadFail::Message(step_err(err)));
    }
    let row = sqlx::query_as::<_, FileRow>(
        "SELECT id, tenant_id, status, content_type, byte_size, sha256, path, token_hash \
         FROM files WHERE id = $1 FOR UPDATE",
    )
    .bind(file_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| UploadFail::Message(err.to_string()))?;
    let Some(row) = row else {
        let _ = tx.rollback().await;
        return Err(UploadFail::Missing);
    };
    if row.status != "pending" {
        let _ = tx.rollback().await;
        return Err(UploadFail::Conflict);
    }
    let stored = row.token_hash.clone().unwrap_or_default();
    if !hash_eq(&stored, &token_hash(token)) {
        let _ = tx.rollback().await;
        return Err(UploadFail::Unauthorized);
    }
    // Without a bucket, the file moves from `incoming/` to `blobs/` inside the transaction, as before.
    let local = match remote {
        Some(_) => None,
        None => {
            let final_path = root.join("blobs").join(file_id);
            if let Err(err) = tokio::fs::create_dir_all(root.join("blobs")).await {
                let _ = tx.rollback().await;
                return Err(UploadFail::Message(err.to_string()));
            }
            if let Err(err) = tokio::fs::rename(&staged.path, &final_path).await {
                let _ = tx.rollback().await;
                return Err(UploadFail::Message(err.to_string()));
            }
            Some(Placed::Local(final_path))
        }
    };
    let Some(placed) = remote.or(local.as_ref()) else {
        let _ = tx.rollback().await;
        return Err(UploadFail::Message("no destination for the bytes".into()));
    };
    // The local copy is undone here; `publish` undoes the remote one.
    let undo_local = async {
        if let Some(local) = &local {
            local.discard().await;
        }
    };
    let rel = placed.rel(file_id);
    let updated = sqlx::query(
        "UPDATE files \
         SET status = 'ready', byte_size = $2, sha256 = $3, path = $4, token_hash = NULL \
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(file_id)
    .bind(staged.byte_size)
    .bind(&staged.sha256)
    .bind(&rel)
    .execute(&mut *tx)
    .await;
    let updated = match updated {
        Ok(done) => done.rows_affected(),
        Err(err) => {
            let _ = tx.rollback().await;
            undo_local.await;
            return Err(UploadFail::Message(err.to_string()));
        }
    };
    if updated != 1 {
        let _ = tx.rollback().await;
        undo_local.await;
        return Err(UploadFail::Conflict);
    }
    let before = meta_value(&row);
    let after = json!({
        "fileId": file_id,
        "status": "ready",
        "contentType": row.content_type,
        "byteSize": staged.byte_size,
        "sha256": staged.sha256,
    });
    let change = Change {
        table: FILES_TABLE.to_string(),
        id: file_id.to_string(),
        tenant_id: row.tenant_id,
        before: Some(before),
        after: Some(after),
    };
    if let Err(err) = mutate::write_commit(&mut tx, &[change]).await {
        let _ = tx.rollback().await;
        undo_local.await;
        return Err(UploadFail::Message(step_err(err)));
    }
    if let Err(err) = tx.commit().await {
        undo_local.await;
        return Err(UploadFail::Unknown(err.to_string()));
    }
    Ok(())
}

fn meta_value(row: &FileRow) -> Value {
    json!({
        "fileId": row.id,
        "status": row.status,
        "contentType": row.content_type,
        "byteSize": row.byte_size,
        "sha256": row.sha256,
    })
}

fn remove_bytes(root: &Path, id: &str, rel: Option<&str>) {
    if !valid_id(id) {
        return;
    }
    if let Some(rel) = rel
        && let Some(path) = safe_relative(root, rel)
    {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_file(root.join("blobs").join(id));
    let incoming = root.join("incoming");
    let prefix = format!("{id}.");
    let Ok(entries) = std::fs::read_dir(&incoming) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn safe_relative(root: &Path, rel: &str) -> Option<PathBuf> {
    let path = Path::new(rel);
    if path.is_absolute() {
        return None;
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    // `.vitral-restore` holds the tree of a restore. It is not a user file: even if a row
    // points there, it is neither served nor deleted through that path.
    if path.components().next().is_some_and(|component| component.as_os_str() == crate::backup::RESTORE_DIR) {
        return None;
    }
    Some(root.join(path))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|ch| ch.is_ascii_alphanumeric())
}

fn valid_label(value: &str) -> bool {
    !value.is_empty() && value.len() <= 200 && value.chars().all(|ch| !ch.is_control())
}

fn valid_content_type(value: &str) -> bool {
    !value.is_empty() && value.len() <= 200 && value.chars().all(|ch| matches!(ch, ' '..='~'))
}

fn file_exceeds_cap(byte_size: Option<i64>, len: u64) -> bool {
    if len > MAX_FILE_BYTES {
        return true;
    }
    match byte_size {
        Some(size) => u64::try_from(size)
            .map(|size| size > MAX_FILE_BYTES)
            .unwrap_or(true),
        None => false,
    }
}

fn content_length_over(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|len| len > MAX_FILE_BYTES)
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

fn token_hash(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn hash_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn step_err(err: mutate::StepErr) -> String {
    match err {
        mutate::StepErr::Internal(message) => message,
        mutate::StepErr::Retry | mutate::StepErr::Conflict => "retry".into(),
    }
}

fn text(status: StatusCode, message: &str) -> Response {
    (status, message.to_string()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn does_not_serve_restore_directory() {
        let root = Path::new("/data/files");
        assert_eq!(safe_relative(root, "blobs/abc").as_deref(), Some(Path::new("/data/files/blobs/abc")));
        assert!(safe_relative(root, ".vitral-restore").is_none());
        assert!(safe_relative(root, ".vitral-restore/before-restore-x/blobs/abc").is_none());
        assert!(safe_relative(root, "blobs/../../.vitral-restore/x").is_none());
        assert!(safe_relative(root, "/data/files/.vitral-restore/x").is_none());
    }
}
