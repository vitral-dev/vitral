//! Scheduled backups and restore: Postgres (`pg_dump -Fc`) plus the files in `FILE_ROOT`.
//!
//! A backup is a directory `vitral-YYYYMMDDTHHMMSSZ/` with:
//! - `db.dump`: `pg_dump --format=custom`, of the whole database (or only the engine schema if it is not
//!   `public`, as in tests). It runs against an exported snapshot (`pg_export_snapshot`): the
//!   counts and the document fingerprint in the manifest are from that same snapshot.
//! - `files.zip`: the files in `FILE_ROOT` (without `incoming/`, which are unfinished uploads, or
//!   `.vitral-restore/`, the area of a restore), uncompressed.
//! - `manifest.json`: SHA-256 and size of each part, counts per table, and a fingerprint of the documents.
//!
//! It is written in `NAME.partial/`, verified there (checksums and `pg_restore --list`) and only then
//! renamed: a directory without `.partial` is complete and verified. Then local backups are pruned,
//! it is uploaded to S3 if configured (the manifest last: without a manifest it is not complete),
//! S3 backups are pruned, and `VITRAL_ALERT_BACKUP_FILE` is touched (the `backup_stale` alert from #53 watches its
//! age).
//!
//! Order: the database first and the files after. A file uploaded between the two parts is left
//! extra (harmless); one deleted and swept in between is missing and is counted in `files.missing`.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::crons::CronExpr;

pub const DB_FILE: &str = "db.dump";
pub const FILES_FILE: &str = "files.zip";
pub const MANIFEST_FILE: &str = "manifest.json";

/// Reserved directory inside `FILE_ROOT`. The restore is extracted there and the previous tree
/// stays there (`before-restore-…`). It is not an engine file (`blobs/`, `incoming/`): it is not
/// included in backups and is not served.
pub const RESTORE_DIR: &str = ".vitral-restore";

/// Marker of a half-finished tree swap. It lives inside [`RESTORE_DIR`] only while the swap lasts.
const SWAP_MARKER: &str = "SWAP";
const PHASE_ASIDE: &str = "moving-aside";
const PHASE_IN: &str = "moving-in";

#[derive(Clone, Debug)]
pub struct S3 {
    /// `https://<account>.r2.cloudflarestorage.com`, `https://s3.us-east-1.amazonaws.com`, MinIO…
    /// Path style: `{endpoint}/{bucket}/{key}`.
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub dir: PathBuf,
    pub keep: usize,
    pub cron: Option<String>,
    pub s3: Option<S3>,
    pub pg_dump: String,
    pub pg_restore: String,
    pub alert_file: Option<PathBuf>,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// `VITRAL_BACKUP_DIR` (in the image, `/data/backups`). `/admin/export` puts its temporary file there.
pub fn dir_from_env() -> PathBuf {
    PathBuf::from(var("VITRAL_BACKUP_DIR").unwrap_or_else(|| "./data/backups".into()))
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let cron = var("VITRAL_BACKUP_CRON");
        if let Some(expr) = &cron {
            CronExpr::parse(expr).map_err(|e| format!("VITRAL_BACKUP_CRON: {e}"))?;
        }
        let keep = match var("VITRAL_BACKUP_KEEP") {
            Some(v) => v.parse::<usize>().ok().filter(|n| *n >= 1).ok_or("VITRAL_BACKUP_KEEP: must be an integer ≥ 1")?,
            None => 7,
        };
        let s3 = match var("VITRAL_BACKUP_S3_BUCKET") {
            None => None,
            Some(bucket) => {
                let need = |n: &str| var(n).ok_or_else(|| format!("VITRAL_BACKUP_S3_BUCKET is set but {n} is missing"));
                let mut prefix = var("VITRAL_BACKUP_S3_PREFIX").unwrap_or_else(|| "vitral/".into());
                if !prefix.is_empty() && !prefix.ends_with('/') {
                    prefix.push('/');
                }
                let endpoint = need("VITRAL_BACKUP_S3_ENDPOINT")?.trim_end_matches('/').to_string();
                if !endpoint.starts_with("https://") && !endpoint.starts_with("http://") {
                    return Err("VITRAL_BACKUP_S3_ENDPOINT: expected an http(s):// URL".into());
                }
                Some(S3 {
                    endpoint,
                    bucket,
                    region: var("VITRAL_BACKUP_S3_REGION").unwrap_or_else(|| "auto".into()),
                    prefix,
                    access_key: need("VITRAL_BACKUP_S3_ACCESS_KEY_ID")?,
                    secret_key: need("VITRAL_BACKUP_S3_SECRET_ACCESS_KEY")?,
                })
            }
        };
        Ok(Self {
            dir: dir_from_env(),
            keep,
            cron,
            s3,
            pg_dump: var("VITRAL_PG_DUMP").unwrap_or_else(|| "pg_dump".into()),
            pg_restore: var("VITRAL_PG_RESTORE").unwrap_or_else(|| "pg_restore".into()),
            alert_file: var("VITRAL_ALERT_BACKUP_FILE").map(PathBuf::from),
        })
    }
}

/// What gets backed up: the database at `url` (all of it, or only `schema`) and the files in `file_root`.
#[derive(Clone, Debug)]
pub struct Target {
    pub url: String,
    /// `None`: the whole database (production, schema `public`).
    pub schema: Option<String>,
    pub file_root: PathBuf,
}

impl Target {
    /// The schema of the engine pool: `public` backs up the whole database.
    pub async fn of(pool: &PgPool, url: &str, file_root: &Path) -> Result<Self, String> {
        let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            url: url.to_string(),
            schema: (schema != "public").then_some(schema),
            file_root: file_root.to_path_buf(),
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Part {
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FilesPart {
    pub bytes: u64,
    pub sha256: String,
    pub count: u64,
    /// `ready` files in the snapshot whose blob was not on disk at packing time.
    pub missing: u64,
}

/// Counts and fingerprint of the backup snapshot; the restore measures them again and compares.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Contents {
    /// Documents per scene table.
    pub documents: std::collections::BTreeMap<String, i64>,
    /// Unordered sum of one hash per document: it changes if any document changes.
    #[serde(rename = "documentsDigest")]
    pub documents_digest: String,
    #[serde(rename = "filesReady")]
    pub files_ready: i64,
    #[serde(rename = "lastCommit")]
    pub last_commit: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub name: String,
    /// RFC 3339, UTC.
    #[serde(rename = "createdAt")]
    pub created_at: String,
    pub database: String,
    pub schema: Option<String>,
    #[serde(rename = "engineVersion")]
    pub engine_version: String,
    pub db: Part,
    pub files: FilesPart,
    pub contents: Contents,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_file(path: &Path) -> Result<Part, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        h.update(&buf[..n]);
    }
    Ok(Part { bytes, sha256: hex(&h.finalize()) })
}

/// The URL without the password (it goes in `PGPASSWORD`, not on the command line that `ps` shows).
fn split_password(url: &str) -> Result<(String, Option<String>), String> {
    let mut u = reqwest::Url::parse(url).map_err(|_| "invalid DATABASE_URL".to_string())?;
    let pw = u.password().map(percent_decode);
    if pw.is_some() {
        u.set_password(None).map_err(|_| "invalid DATABASE_URL".to_string())?;
    }
    Ok((u.to_string(), pw))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn run_tool(program: &str, args: &[String], url: &str) -> Result<String, String> {
    let (clean, pw) = split_password(url)?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).arg("--dbname").arg(&clean).kill_on_drop(true);
    if let Some(pw) = pw {
        cmd.env("PGPASSWORD", pw);
    }
    let out = cmd
        .output()
        .await
        .map_err(|e| format!("could not run {program}: {e} (is it installed? see docs/operations/backups.md)"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("{program} failed: {}", err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Counts and fingerprint inside the transaction `tx` (the one with the exported snapshot).
async fn measure(tx: &mut sqlx::PgConnection) -> Result<Contents, String> {
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT table_name, count(*)::bigint FROM documents GROUP BY 1 ORDER BY 1")
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    let digest: String = sqlx::query_scalar(
        "SELECT count(*)::text || ':' || coalesce(sum(('x' || substr(md5(table_name || '/' || id || '/' || data::text), 1, 15))::bit(60)::bigint), 0)::text \
         FROM documents",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let files_ready: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM files WHERE status = 'ready'")
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let last_commit: i64 = sqlx::query_scalar("SELECT coalesce(max(num), 0)::bigint FROM commits")
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Contents { documents: rows.into_iter().collect(), documents_digest: digest, files_ready, last_commit })
}

/// `vitral-YYYYMMDDTHHMMSSZ`, plus `-0002`, `-0003`… if there is already one in that second. With
/// padding, text order is creation order (without it, `-10` sorted before `-9`).
fn new_name(dir: &Path, at: DateTime<Utc>) -> String {
    let base = format!("vitral-{}", at.format("%Y%m%dT%H%M%SZ"));
    let mut name = base.clone();
    let mut n = 2;
    while dir.join(&name).exists() || dir.join(format!("{name}.partial")).exists() {
        name = format!("{base}-{n:04}");
        n += 1;
    }
    name
}

/// A valid backup name: a single `vitral-` component with letters, digits and hyphens. Anything
/// that comes from a manifest or from S3 is checked with this before it is used in a path.
pub fn valid_name(name: &str) -> bool {
    name.starts_with("vitral-")
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Packs `root` (without `incoming/` or [`RESTORE_DIR`]) into `out`. Returns how many files went in.
fn zip_files(root: &Path, out: &Path) -> Result<u64, String> {
    use zip::write::SimpleFileOptions;
    let file = std::fs::File::create(out).map_err(|e| e.to_string())?;
    let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let opts = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    let mut count = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && dir == root => break,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            let rel = path.strip_prefix(root).map_err(|e| e.to_string())?;
            // `incoming/` holds unfinished uploads. `RESTORE_DIR` is the area of this restore
            // (and whatever a previous one left): they are not engine files.
            if rel == Path::new("incoming") || rel == Path::new(RESTORE_DIR) {
                continue;
            }
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                let name = rel.to_string_lossy().replace('\\', "/");
                zw.start_file(name, opts).map_err(|e| e.to_string())?;
                let mut src = std::fs::File::open(&path).map_err(|e| e.to_string())?;
                std::io::copy(&mut src, &mut zw).map_err(|e| e.to_string())?;
                count += 1;
            }
        }
    }
    zw.finish().map_err(|e| e.to_string())?.flush().map_err(|e| e.to_string())?;
    Ok(count)
}

/// Extracts `zip` into `root`, which must be a new, empty directory (see `restore`): there are no
/// pre-existing links to follow. Only relative paths without `..` (`enclosed_name`) and only regular
/// files; a symbolic link in the ZIP is an error. So is a path whose first component is
/// [`RESTORE_DIR`]: it would overwrite the restore area.
fn unzip_files(zip_path: &Path, root: &Path) -> Result<u64, String> {
    let file = std::fs::File::open(zip_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    std::fs::create_dir(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let mut n = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("unsafe path in {FILES_FILE}: {}", entry.name()));
        };
        if rel.components().next().is_some_and(|component| component.as_os_str() == RESTORE_DIR) {
            return Err(format!("reserved path in {FILES_FILE}: {}", entry.name()));
        }
        if entry.is_dir() {
            continue;
        }
        if entry.is_symlink() {
            return Err(format!("symbolic link in {FILES_FILE}: {}", entry.name()));
        }
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|e| format!("{}: {e}", dest.display()))?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        out.sync_all().map_err(|e| e.to_string())?;
        n += 1;
    }
    std::fs::create_dir_all(root.join("incoming")).map_err(|e| e.to_string())?;
    Ok(n)
}

fn entry_names(dir: &Path) -> Result<Vec<OsString>, String> {
    let read = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut names = Vec::new();
    for entry in read {
        names.push(entry.map_err(|e| format!("{}: {e}", dir.display()))?.file_name());
    }
    names.sort();
    Ok(names)
}

fn dir_is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).ok().is_some_and(|mut read| read.next().is_none())
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    let file = std::fs::File::open(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    file.sync_all().map_err(|e| format!("{}: {e}", dir.display()))
}

/// Free name `what-<date>-<hex>` inside `parent` (same disk as `FILE_ROOT`).
fn unique_child(parent: &Path, what: &str) -> Result<PathBuf, String> {
    for _ in 0..8 {
        let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
        let path = parent.join(format!("{what}-{stamp}-{:08x}", rand::random::<u32>()));
        if std::fs::symlink_metadata(&path).is_err() {
            return Ok(path);
        }
    }
    Err(format!("no free name in {}", parent.display()))
}

fn marker_text(phase: &str, staging: &Path, previous: Option<&Path>) -> String {
    let previous = previous.map(|path| path.display().to_string()).unwrap_or_else(|| "-".into());
    format!("phase: {phase}\nextracted: {}\nprevious: {previous}\n", staging.display())
}

fn write_marker(reserved: &Path, phase: &str, staging: &Path, previous: Option<&Path>) -> Result<(), String> {
    let path = reserved.join(SWAP_MARKER);
    let tmp = reserved.join(format!(".{SWAP_MARKER}.tmp"));
    {
        let mut file = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        file.write_all(marker_text(phase, staging, previous).as_bytes())
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        file.sync_all().map_err(|e| format!("{}: {e}", tmp.display()))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    sync_dir(reserved)
}

fn remove_marker(reserved: &Path) -> Result<(), String> {
    for name in [SWAP_MARKER.to_string(), format!(".{SWAP_MARKER}.tmp")] {
        let path = reserved.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("{}: {err}", path.display())),
        }
    }
    sync_dir(reserved)
}

/// If there is a `SWAP`, the previous restore did not finish. Nothing is touched: the marker has to
/// be deleted and the restore run again. What was interrupted stays under [`RESTORE_DIR`] and a new tree goes in.
fn interrupted_restore(root: &Path) -> Result<(), String> {
    let marker = root.join(RESTORE_DIR).join(SWAP_MARKER);
    let text = match std::fs::read_to_string(&marker) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("{}: {err}", marker.display())),
    };
    let text = if text.is_empty() || text.ends_with('\n') { text } else { format!("{text}\n") };
    Err(format!(
        "there is a half-finished file restore ({}). {text}The previous tree and the backup tree are under {}. Delete the marker and restore again: whatever was interrupted stays there and a freshly extracted tree goes in. Nothing was touched.",
        marker.display(),
        root.join(RESTORE_DIR).display(),
    ))
}

fn locate(previous: Option<&Path>, staging: &Path, marker: &Path) -> String {
    let previous = previous.map(|path| path.display().to_string()).unwrap_or_else(|| "-".into());
    format!("Previous tree: {previous}. Backup tree: {}. Marker: {}.", staging.display(), marker.display())
}

fn move_names(from: &Path, to: &Path, names: &[OsString]) -> Result<(), String> {
    for name in names {
        let src = from.join(name);
        let dst = to.join(name);
        if std::fs::symlink_metadata(&dst).is_ok() {
            return Err(format!("{} already exists", dst.display()));
        }
        std::fs::rename(&src, &dst).map_err(|e| format!("could not move {} to {}: {e}", src.display(), dst.display()))?;
    }
    Ok(())
}

/// Returns what could not be moved back. Whatever is not in `from` was already moved (or never arrived).
fn move_back(from: &Path, to: &Path, names: &[OsString]) -> Result<(), String> {
    for name in names {
        let src = from.join(name);
        if std::fs::symlink_metadata(&src).is_err() {
            continue;
        }
        let dst = to.join(name);
        if let Err(err) = std::fs::rename(&src, &dst) {
            return Err(format!("could not move {} back to {}: {err}", src.display(), dst.display()));
        }
    }
    Ok(())
}

/// `restore-…` left by an earlier interruption (an extraction or a `pg_restore` that did not get to
/// clean up). They are not `before-restore-…`: each one is a copy of the files and the new restore does not use it.
fn leftover_extracts(reserved: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(reserved) else { return Vec::new() };
    let mut paths = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("restore-") && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            paths.push(entry.path());
        }
    }
    paths.sort();
    paths
}

fn warn_leftover_extracts(reserved: &Path) {
    for path in leftover_extracts(reserved) {
        eprintln!(
            "restore: {} was left by a restore that did not finish (it is a copy of the files; delete it once you have confirmed)",
            path.display()
        );
    }
}

/// Removes the reserved directory if it is empty, and `root` only if this restore created it.
fn drop_empty_reserved(root: &Path, created_root: bool) {
    let reserved = root.join(RESTORE_DIR);
    if reserved.join(SWAP_MARKER).is_file() {
        return;
    }
    if dir_is_empty(&reserved) {
        let _ = std::fs::remove_dir(&reserved);
    }
    if created_root && dir_is_empty(root) {
        let _ = std::fs::remove_dir(root);
    }
}

/// Deletes `staging` (it must be a child of [`RESTORE_DIR`]) and, if it is now empty, the reserved area.
fn abandon_staging(root: &Path, staging: &Path, created_root: bool) {
    let reserved = root.join(RESTORE_DIR);
    if staging.parent() == Some(reserved.as_path()) {
        let _ = std::fs::remove_dir_all(staging);
    }
    drop_empty_reserved(root, created_root);
}

#[derive(Debug)]
struct Prepared {
    staging: PathBuf,
    created_root: bool,
}

/// Prepares `FILE_ROOT/RESTORE_DIR/restore-…` without creating the extraction directory yet.
/// If `FILE_ROOT` does not exist, it creates it: a mount point already exists, so this only happens
/// when there is no tree yet.
fn begin_staging(root: &Path) -> Result<Prepared, String> {
    if root.symlink_metadata().is_ok() && !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    interrupted_restore(root)?;
    let created_root = root.symlink_metadata().is_err();
    if created_root {
        std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    }
    let reserved = root.join(RESTORE_DIR);
    if let Err(err) = std::fs::create_dir_all(&reserved) {
        if created_root {
            let _ = std::fs::remove_dir(root);
        }
        return Err(format!("{}: {err}", reserved.display()));
    }
    warn_leftover_extracts(&reserved);
    let staging = match unique_child(&reserved, "restore") {
        Ok(path) => path,
        Err(err) => {
            drop_empty_reserved(root, created_root);
            return Err(err);
        }
    };
    Ok(Prepared { staging, created_root })
}

#[derive(Debug)]
struct StagedTree {
    staging: PathBuf,
    created_root: bool,
    files: u64,
}

fn stage_archive(root: &Path, zip_path: &Path) -> Result<StagedTree, String> {
    let prepared = begin_staging(root)?;
    match unzip_files(zip_path, &prepared.staging) {
        Ok(files) => Ok(StagedTree { staging: prepared.staging, created_root: prepared.created_root, files }),
        Err(err) => {
            abandon_staging(root, &prepared.staging, prepared.created_root);
            Err(err)
        }
    }
}

/// Puts the tree already extracted in `staging` into `root` without renaming or deleting `root`.
///
/// `staging` is inside `root`/[`RESTORE_DIR`], so every `rename` stays on the same
/// file system (a volume mounted at `root` cannot be renamed: EBUSY; a sibling
/// could live on another disk: EXDEV). Order, so that an interruption can be recovered:
/// 1. `before-restore-…` is created if there was something to move aside, and `SWAP` is written.
/// 2. Every entry in `root` except [`RESTORE_DIR`] is moved aside, and that directory and `root`
///    are synced. If the `sync` fails, it is undone just as if a `rename` had failed: `moving-in`
///    is never recorded before the move-aside is complete.
/// 3. Every entry in `staging` is moved up into `root`.
/// 4. `staging` and `SWAP` are deleted. `before-restore-…` stays.
///
/// If step 2 or 3 fails, it tries to undo. If the undo also fails, `SWAP` stays and the
/// error says where each tree is. Deleting `SWAP` and restoring again is safe in that state:
/// whatever was interrupted stays under [`RESTORE_DIR`] and a freshly extracted tree goes in.
fn swap_file_root(root: &Path, staging: &Path) -> Result<Option<PathBuf>, String> {
    if !root.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    let reserved = root.join(RESTORE_DIR);
    if staging.parent() != Some(reserved.as_path()) {
        return Err(format!(
            "the extracted tree {} must be inside {}",
            staging.display(),
            reserved.display()
        ));
    }
    if !staging.is_dir() {
        return Err(format!("{} is not a directory", staging.display()));
    }
    let marker = reserved.join(SWAP_MARKER);
    if marker.is_file() {
        // Same check as at the start: the error names both paths and stops.
        interrupted_restore(root)?;
    }
    let staged = entry_names(staging)?;
    if staged.iter().any(|name| name == RESTORE_DIR) {
        return Err(format!("{FILES_FILE} contains a {RESTORE_DIR}, which is reserved for restores"));
    }
    let user: Vec<OsString> = entry_names(root)?.into_iter().filter(|name| name != RESTORE_DIR).collect();
    let previous = if user.is_empty() { None } else { Some(unique_child(&reserved, "before-restore")?) };
    if let Some(prev) = &previous && let Err(err) = std::fs::create_dir(prev) {
        return Err(format!(
            "the database is already restored, but {} could not be created: {err}. {} was not modified. The backup files are in {}",
            prev.display(),
            root.display(),
            staging.display()
        ));
    }
    let phase = if previous.is_some() { PHASE_ASIDE } else { PHASE_IN };
    if let Err(err) = write_marker(&reserved, phase, staging, previous.as_deref()) {
        if let Some(prev) = &previous {
            let _ = std::fs::remove_dir(prev);
        }
        return Err(format!(
            "the database is already restored, but the swap could not be recorded in {}: {err}. {} was not modified. The backup files are in {}",
            reserved.display(),
            root.display(),
            staging.display()
        ));
    }
    if let Some(prev) = &previous {
        // Syncing the moved-aside tree is part of the step: if it fails, `moving-in` is not recorded.
        if let Err(err) = move_names(root, prev, &user).and_then(|()| sync_dir(prev)).and_then(|()| sync_dir(root)) {
            let undo = move_back(prev, root, &user);
            let _ = sync_dir(root);
            return match undo {
                Ok(()) => {
                    let _ = std::fs::remove_dir(prev);
                    let mut msg = format!(
                        "the database is already restored, but the contents of {} could not be moved aside ({err}). {} was left as it was. The backup files are in {}",
                        root.display(),
                        root.display(),
                        staging.display()
                    );
                    if let Err(marker_err) = remove_marker(&reserved) {
                        msg.push_str(&format!(" Could not delete the marker {}: {marker_err}.", marker.display()));
                    }
                    Err(msg)
                }
                Err(undo_err) => Err(format!(
                    "the database is already restored and the file swap was left half-done ({err}; while undoing: {undo_err}). {}",
                    locate(Some(prev.as_path()), staging, &marker)
                )),
            };
        }
        if let Err(err) = write_marker(&reserved, PHASE_IN, staging, Some(prev.as_path())) {
            return Err(format!(
                "the database is already restored. The previous contents of {} are already in {}. The backup contents are still complete in {}. {} was left without those files. Marker: {} ({err}).",
                root.display(),
                prev.display(),
                staging.display(),
                root.display(),
                marker.display()
            ));
        }
    }
    if let Err(err) = move_names(staging, root, &staged) {
        let undo_new = move_back(root, staging, &staged);
        let undo_old = if let Some(prev) = &previous { move_back(prev, root, &user) } else { Ok(()) };
        return match (undo_new, undo_old) {
            (Ok(()), Ok(())) => {
                if let Some(prev) = &previous {
                    let _ = std::fs::remove_dir(prev);
                }
                let mut msg = format!(
                    "the database is already restored, but {} could not be placed in {} ({err}). {} was left as it was. The backup files are in {}",
                    staging.display(),
                    root.display(),
                    root.display(),
                    staging.display()
                );
                if let Err(marker_err) = remove_marker(&reserved) {
                    msg.push_str(&format!(" Could not delete the marker {}: {marker_err}.", marker.display()));
                }
                Err(msg)
            }
            _ => Err(format!(
                "the database is already restored and the file swap was left half-done ({err}). {}",
                locate(previous.as_deref(), staging, &marker)
            )),
        };
    }
    if let Err(err) = sync_dir(root) {
        return Err(format!(
            "the database is already restored and the files are already in {}. Could not finish the swap ({err}). {}",
            root.display(),
            locate(previous.as_deref(), staging, &marker)
        ));
    }
    if let Err(err) = std::fs::remove_dir(staging) {
        eprintln!("restore: could not delete the empty directory {}: {err}", staging.display());
    }
    if let Err(err) = remove_marker(&reserved) {
        return Err(format!(
            "the database is already restored and the files are already in {}. Could not finish the swap ({err}). {}",
            root.display(),
            locate(previous.as_deref(), staging, &marker)
        ));
    }
    if previous.is_none() {
        drop_empty_reserved(root, false);
    }
    Ok(previous)
}

/// Takes a full backup into `cfg.dir` (and to S3 if configured), prunes, and touches the alert
/// file. Returns the manifest.
pub async fn run(pool: &PgPool, target: &Target, cfg: &Config) -> Result<Manifest, String> {
    std::fs::create_dir_all(&cfg.dir).map_err(|e| format!("{}: {e}", cfg.dir.display()))?;
    let at = Utc::now();
    // `create_dir` (not `_all`) is atomic: two concurrent runs never share a directory.
    let (name, partial) = loop {
        let name = new_name(&cfg.dir, at);
        let partial = cfg.dir.join(format!("{name}.partial"));
        match std::fs::create_dir(&partial) {
            Ok(()) => break (name, partial),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", partial.display())),
        }
    };
    let out = run_into(pool, target, cfg, &name, &partial, at).await;
    let manifest = match out {
        Ok(m) => m,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&partial);
            return Err(err);
        }
    };
    // It is verified while still `.partial` (list and prune do not see it): one that fails never takes
    // a retention slot or causes a good one to be pruned.
    if let Err(err) = verify(&partial, cfg).await {
        let _ = std::fs::remove_dir_all(&partial);
        return Err(err);
    }
    let done = cfg.dir.join(&name);
    std::fs::rename(&partial, &done).map_err(|e| e.to_string())?;
    // Local first: if S3 fails, the disk is still pruned (otherwise it would fill up with every attempt).
    if let Err(err) = prune_local(cfg) {
        eprintln!("backup: could not prune local backups: {err}");
    }
    if let Some(s3) = &cfg.s3 {
        // If the upload fails, the alert file is not touched: `backup_stale` raises the alarm.
        upload(s3, &name, &done).await?;
        if let Err(err) = prune_s3(cfg, s3).await {
            eprintln!("backup: could not prune S3: {err}");
        }
    }
    if let Some(f) = &cfg.alert_file {
        if let Some(parent) = f.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(f, format!("{}\n{}\n", manifest.created_at, manifest.name))
            .map_err(|e| format!("VITRAL_ALERT_BACKUP_FILE: {e}"))?;
    }
    Ok(manifest)
}

async fn run_into(
    pool: &PgPool,
    target: &Target,
    cfg: &Config,
    name: &str,
    partial: &Path,
    at: DateTime<Utc>,
) -> Result<Manifest, String> {
    // Exported snapshot: pg_dump imports it, so the manifest describes exactly what was backed up.
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    sqlx::query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    // The engine pool cuts statements off at 30 s and idle transactions at 120 s: measuring
    // a large database or waiting for a long pg_dump with the snapshot open goes beyond that. Only in this
    // transaction (`SET LOCAL`); when it ends, the connection goes back to its limits.
    for set in ["SET LOCAL statement_timeout = 0", "SET LOCAL idle_in_transaction_session_timeout = 0"] {
        sqlx::query(set).execute(&mut *conn).await.map_err(|e| e.to_string())?;
    }
    let snapshot_and_contents = async {
        let snap: String = sqlx::query_scalar("SELECT pg_export_snapshot()")
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| e.to_string())?;
        let contents = measure(&mut conn).await?;
        let paths: Vec<String> = sqlx::query_scalar("SELECT path FROM files WHERE status = 'ready' AND path IS NOT NULL")
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| e.to_string())?;
        let database: String = sqlx::query_scalar("SELECT current_database()::text")
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| e.to_string())?;
        let mut args = vec![
            "--format=custom".to_string(),
            "--no-owner".to_string(),
            format!("--snapshot={snap}"),
            "--file".to_string(),
            partial.join(DB_FILE).to_string_lossy().into_owned(),
        ];
        if let Some(schema) = &target.schema {
            args.push(format!("--schema={schema}"));
        }
        run_tool(&cfg.pg_dump, &args, &target.url).await?;
        Ok::<_, String>((contents, paths, database))
    }
    .await;
    let _ = sqlx::query("COMMIT").execute(&mut *conn).await;
    drop(conn);
    let (contents, paths, database) = snapshot_and_contents?;
    let (root, zip_out) = (target.file_root.clone(), partial.join(FILES_FILE));
    let (count, missing) = tokio::task::spawn_blocking(move || {
        let count = zip_files(&root, &zip_out)?;
        // Files that live in the bucket (`s3:…`) do not go into the ZIP and do not count as missing.
        let missing = paths.iter().filter(|p| !p.starts_with("s3:") && !root.join(p).is_file()).count() as u64;
        Ok::<_, String>((count, missing))
    })
    .await
    .map_err(|e| e.to_string())??;
    let (db_path, files_path) = (partial.join(DB_FILE), partial.join(FILES_FILE));
    let (db, files) = tokio::task::spawn_blocking(move || Ok::<_, String>((sha256_file(&db_path)?, sha256_file(&files_path)?)))
        .await
        .map_err(|e| e.to_string())??;
    let manifest = Manifest {
        format: 1,
        name: name.to_string(),
        created_at: at.to_rfc3339(),
        database,
        schema: target.schema.clone(),
        engine_version: env!("CARGO_PKG_VERSION").to_string(),
        db,
        files: FilesPart { bytes: files.bytes, sha256: files.sha256, count, missing },
        contents,
    };
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    let mpath = partial.join(MANIFEST_FILE);
    std::fs::write(&mpath, text).map_err(|e| e.to_string())?;
    Ok(manifest)
}

pub fn read_manifest(dir: &Path) -> Result<Manifest, String> {
    let text = std::fs::read_to_string(dir.join(MANIFEST_FILE))
        .map_err(|e| format!("{}: no manifest ({e}); incomplete backup?", dir.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("invalid manifest: {e}"))
}

/// Checks a backup without restoring it: SHA-256 checksums, `pg_restore --list`, and the ZIP.
pub async fn verify(dir: &Path, cfg: &Config) -> Result<Manifest, String> {
    let m = read_manifest(dir)?;
    let (db_path, files_path) = (dir.join(DB_FILE), dir.join(FILES_FILE));
    let (db, files, entries) = tokio::task::spawn_blocking(move || {
        let db = sha256_file(&db_path)?;
        let files = sha256_file(&files_path)?;
        let f = std::fs::File::open(&files_path).map_err(|e| e.to_string())?;
        let archive = zip::ZipArchive::new(f).map_err(|e| format!("{FILES_FILE}: {e}"))?;
        Ok::<_, String>((db, files, archive.len() as u64))
    })
    .await
    .map_err(|e| e.to_string())??;
    if db != m.db {
        return Err(format!("{DB_FILE}: checksum does not match the manifest"));
    }
    if files.sha256 != m.files.sha256 || files.bytes != m.files.bytes {
        return Err(format!("{FILES_FILE}: checksum does not match the manifest"));
    }
    if entries != m.files.count {
        return Err(format!("{FILES_FILE}: {entries} files, the manifest says {}", m.files.count));
    }
    // `--list` reads the whole dump index without connecting.
    let out = tokio::process::Command::new(&cfg.pg_restore)
        .arg("--list")
        .arg(dir.join(DB_FILE))
        .output()
        .await
        .map_err(|e| format!("could not run {}: {e}", cfg.pg_restore))?;
    if !out.status.success() {
        return Err(format!("pg_restore --list: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    if !String::from_utf8_lossy(&out.stdout).contains("TABLE DATA") {
        return Err(format!("{DB_FILE}: contains no table data"));
    }
    Ok(m)
}

#[derive(Debug)]
pub struct Restored {
    pub manifest: Manifest,
    pub files: u64,
    pub contents: Contents,
}

/// Absolute `FILE_ROOT` without touching the disk. The `SWAP` marker and the errors use this path.
fn absolute_root(root: &Path) -> Result<PathBuf, String> {
    std::path::absolute(root).map_err(|e| format!("{}: {e}", root.display()))
}

/// Restores `dir` into `target`. The engine must be stopped.
///
/// 1. Verifies checksums and that the destination matches the backup: same database (`current_database()`, except
///    with `other_database`, which `verify --restore-into` uses) and same schema as the engine. If there is a
///    `SWAP` from a half-finished restore, it stops.
/// 2. Extracts the files into `FILE_ROOT/.vitral-restore/restore-…` (the same file system).
///    If `FILE_ROOT` does not exist, it creates it. If extraction fails, it deletes it if it had just created it
///    and touches nothing else. An interruption (not an error) can leave that `restore-…` behind; the next
///    restore warns about it and keeps it.
/// 3. `pg_restore --clean --if-exists --single-transaction`: if it fails, the database stays as it was
///    and the extracted files are deleted. The contents of `FILE_ROOT` stay the same.
/// 4. Replaces the contents of `FILE_ROOT` with the extracted files, without renaming `FILE_ROOT` (a mount
///    point cannot be renamed). First it moves every entry except `.vitral-restore` aside to
///    `.vitral-restore/before-restore-…`, and then moves the backup entries up. The previous tree
///    stays there until someone deletes it. An interruption halfway leaves `SWAP` with both paths.
///    Deleting `SWAP` and restoring again is safe: whatever was interrupted stays under `.vitral-restore`
///    and a freshly extracted tree goes in.
/// 5. Measures the restored database and compares counts and fingerprint with the manifest.
pub async fn restore(dir: &Path, target: &Target, cfg: &Config, other_database: bool) -> Result<Restored, String> {
    // Only once: the marker and the errors get absolute paths even if `FILE_ROOT` is relative.
    let file_root = absolute_root(&target.file_root)?;
    interrupted_restore(&file_root)?;
    let manifest = verify(dir, cfg).await?;
    if manifest.schema != target.schema {
        return Err(format!(
            "the backup is of {} and the destination is {}",
            manifest.schema.as_deref().unwrap_or("the whole database"),
            target.schema.as_deref().unwrap_or("the whole database"),
        ));
    }
    let schema = target.schema.as_deref().unwrap_or("public");
    let (pool, _) = crate::db::pool_for(&target.url, schema).await?;
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&pool)
        .await
        .map_err(|e| e.to_string())?;
    if !other_database && database != manifest.database {
        pool.close().await;
        return Err(format!(
            "the backup is of database {:?} and DATABASE_URL points to {database:?}",
            manifest.database
        ));
    }
    let root_for_stage = file_root.clone();
    let zip_path = dir.join(FILES_FILE);
    let staged = tokio::task::spawn_blocking(move || stage_archive(&root_for_stage, &zip_path))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
    let staged = match staged {
        Ok(staged) => staged,
        Err(err) => {
            pool.close().await;
            return Err(format!("files: {err} (nothing was touched)"));
        }
    };
    let args = vec![
        "--clean".to_string(),
        "--if-exists".to_string(),
        "--no-owner".to_string(),
        "--no-privileges".to_string(),
        "--single-transaction".to_string(),
        "--exit-on-error".to_string(),
        dir.join(DB_FILE).to_string_lossy().into_owned(),
    ];
    if let Err(err) = run_tool(&cfg.pg_restore, &args, &target.url).await {
        abandon_staging(&file_root, &staged.staging, staged.created_root);
        pool.close().await;
        return Err(format!("{err} (the database was left as it was)"));
    }
    // From here on the database is the backup one. The file swap works entry by entry, inside
    // FILE_ROOT: the directory is not renamed (that would fail with EBUSY if it is a mount point).
    let previous = match swap_file_root(&file_root, &staged.staging) {
        Ok(previous) => previous,
        Err(err) => {
            pool.close().await;
            return Err(err);
        }
    };
    if let Some(previous) = &previous {
        eprintln!(
            "restore: the previous files were left in {} (they are not included in the next backup; delete them once you have confirmed)",
            previous.display()
        );
    }
    // Counts and fingerprint of the result, with the same search_path as the engine.
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    let contents = measure(&mut conn).await;
    drop(conn);
    pool.close().await;
    let contents = contents?;
    if contents != manifest.contents {
        return Err(format!(
            "the restored database does not match the manifest: {:?} vs {:?}",
            contents, manifest.contents
        ));
    }
    Ok(Restored { manifest, files: staged.files, contents })
}

/// Complete backups in `cfg.dir`, newest to oldest.
pub fn list_local(cfg: &Config) -> Result<Vec<Manifest>, String> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&cfg.dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.to_string()),
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_name(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        // The name decides which directory is read (and which one `prune` deletes), not the JSON.
        if let Ok(m) = read_manifest(&entry.path())
            && m.name == name
        {
            out.push(m);
        }
    }
    out.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(out)
}

/// Keeps the newest `keep` backups (local and S3) and deletes `.partial` directories older than 6 hours.
pub async fn prune(cfg: &Config) -> Result<(), String> {
    prune_local(cfg)?;
    if let Some(s3) = &cfg.s3 {
        prune_s3(cfg, s3).await?;
    }
    Ok(())
}

/// Which ones to delete, from a newest-to-oldest list: everything after the
/// `keep`-th complete backup. One with missing files (`files.missing`) does not count: it never
/// causes an older complete one to be deleted.
fn to_prune(newest_first: &[(String, bool)], keep: usize) -> Vec<String> {
    let keep = keep.max(1);
    let mut complete = 0;
    let mut out = Vec::new();
    for (name, is_complete) in newest_first {
        if complete >= keep {
            out.push(name.clone());
        } else if *is_complete {
            complete += 1;
        }
    }
    out
}

pub fn prune_local(cfg: &Config) -> Result<(), String> {
    let all: Vec<(String, bool)> = list_local(cfg)?.into_iter().map(|m| (m.name, m.files.missing == 0)).collect();
    for name in to_prune(&all, cfg.keep) {
        // `list_local` already checked that the name is valid and matches the directory.
        std::fs::remove_dir_all(cfg.dir.join(&name)).map_err(|e| e.to_string())?;
    }
    if let Ok(entries) = std::fs::read_dir(&cfg.dir) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 6 * 3600);
            if name.starts_with("vitral-") && name.ends_with(".partial") && old {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

async fn prune_s3(cfg: &Config, s3: &S3) -> Result<(), String> {
    let names = s3_names(s3).await?;
    let keep = cfg.keep.max(1);
    // Manifests (small) are read from newest backwards only until `keep` complete ones are found.
    let mut seen = Vec::new();
    let mut complete = 0;
    for name in &names {
        if complete >= keep {
            seen.push((name.clone(), true));
            continue;
        }
        let text = s3_request(s3, "GET", &format!("{}{name}/{MANIFEST_FILE}", s3.prefix), &[], None)
            .await?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        let ok = serde_json::from_str::<Manifest>(&text).is_ok_and(|m| m.files.missing == 0 && m.name == *name);
        complete += ok as usize;
        seen.push((name.clone(), ok));
    }
    for name in to_prune(&seen, keep) {
        // The manifest first: once half-deleted, it no longer counts as a backup.
        for part in [MANIFEST_FILE, DB_FILE, FILES_FILE] {
            s3_request(s3, "DELETE", &format!("{}{name}/{part}", s3.prefix), &[], None).await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- S3 (SigV4, path style)

pub(crate) fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || "-_.~".contains(c) || (keep_slash && c == '/') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// S3 SigV4 signature. `headers` are signed (lowercase, without `host` or the date/hash `x-amz-*` headers).
#[allow(clippy::too_many_arguments)]
pub fn sign_v4(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    headers: &[(String, String)],
    payload_hash: &str,
    amz_date: &str,
    region: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    let hmac = crate::alerts::hmac_sha256;
    let date = &amz_date[..8];
    let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (uri_encode(k, false), uri_encode(v, false))).collect();
    q.sort();
    let canonical_query = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    let mut hs: Vec<(String, String)> = vec![
        ("host".into(), host.to_string()),
        ("x-amz-content-sha256".into(), payload_hash.to_string()),
        ("x-amz-date".into(), amz_date.to_string()),
    ];
    hs.extend(headers.iter().map(|(k, v)| (k.to_lowercase(), v.trim().to_string())));
    hs.sort();
    let canonical_headers: String = hs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed = hs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical = format!("{method}\n{}\n{canonical_query}\n{canonical_headers}\n{signed}\n{payload_hash}", uri_encode(path, true));
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&Sha256::digest(canonical.as_bytes())));
    let k = hmac(format!("AWS4{secret_key}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, b"s3");
    let k = hmac(&k, b"aws4_request");
    let sig = hex(&hmac(&k, to_sign.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={sig}")
}

/// Host (with port if present) and path-style path (`/{bucket}/{key}`) of an object.
pub(crate) fn object_location(s3: &S3, key: &str) -> Result<(String, String, String), String> {
    let base = reqwest::Url::parse(&s3.endpoint).map_err(|_| "invalid S3 endpoint")?;
    let host = match base.port() {
        Some(p) => format!("{}:{p}", base.host_str().unwrap_or("")),
        None => base.host_str().unwrap_or("").to_string(),
    };
    let base_path = base.path().trim_end_matches('/');
    Ok((base.scheme().to_string(), host, format!("{base_path}/{}/{key}", s3.bucket)))
}

/// Signed query (SigV4 query parameters, `UNSIGNED-PAYLOAD`) for a GET. `extra` holds parameters
/// that are signed too, such as `response-content-type`.
#[allow(clippy::too_many_arguments)]
pub fn presign_query(
    host: &str,
    path: &str,
    extra: &[(String, String)],
    amz_date: &str,
    expires_secs: i64,
    region: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    let hmac = crate::alerts::hmac_sha256;
    let date = &amz_date[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let mut q: Vec<(String, String)> = vec![
        ("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()),
        ("X-Amz-Credential".into(), format!("{access_key}/{scope}")),
        ("X-Amz-Date".into(), amz_date.to_string()),
        ("X-Amz-Expires".into(), expires_secs.to_string()),
        ("X-Amz-SignedHeaders".into(), "host".into()),
    ];
    q.extend(extra.iter().cloned());
    let mut enc: Vec<(String, String)> = q.iter().map(|(k, v)| (uri_encode(k, false), uri_encode(v, false))).collect();
    enc.sort();
    let canonical_query = enc.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    let canonical = format!("GET\n{}\n{canonical_query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD", uri_encode(path, true));
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&Sha256::digest(canonical.as_bytes())));
    let k = hmac(format!("AWS4{secret_key}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, b"s3");
    let k = hmac(&k, b"aws4_request");
    let sig = hex(&hmac(&k, to_sign.as_bytes()));
    format!("{canonical_query}&X-Amz-Signature={sig}")
}

/// Presigned URL to download `key` for `expires_secs` (S3 accepts up to 7 days).
pub(crate) fn presign_get(s3: &S3, key: &str, expires_secs: i64, extra: &[(String, String)]) -> Result<String, String> {
    let (scheme, host, path) = object_location(s3, key)?;
    let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let expires = expires_secs.clamp(1, 7 * 24 * 3600);
    let query = presign_query(&host, &path, extra, &amz_date, expires, &s3.region, &s3.access_key, &s3.secret_key);
    Ok(format!("{scheme}://{host}{}?{query}", uri_encode(&path, true)))
}

const EMPTY_SHA: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn s3_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6 * 3600))
        .connect_timeout(std::time::Duration::from_secs(20))
        // A redirect would have to be signed again: a clear error is better.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

/// A signed request. `body`: (file, bytes, sha256) for a streaming PUT.
pub(crate) async fn s3_request(
    s3: &S3,
    method: &str,
    key: &str,
    query: &[(String, String)],
    body: Option<(&Path, u64, &str)>,
) -> Result<reqwest::Response, String> {
    s3_request_for(s3, method, key, query, body, std::time::Duration::from_secs(6 * 3600)).await
}

/// Like `s3_request`, with its own time limit for the whole request.
pub(crate) async fn s3_request_for(
    s3: &S3,
    method: &str,
    key: &str,
    query: &[(String, String)],
    body: Option<(&Path, u64, &str)>,
    timeout: std::time::Duration,
) -> Result<reqwest::Response, String> {
    let base = reqwest::Url::parse(&s3.endpoint).map_err(|_| "invalid S3 endpoint")?;
    let host = match base.port() {
        Some(p) => format!("{}:{p}", base.host_str().unwrap_or("")),
        None => base.host_str().unwrap_or("").to_string(),
    };
    let base_path = base.path().trim_end_matches('/');
    let path = if key.is_empty() { format!("{base_path}/{}", s3.bucket) } else { format!("{base_path}/{}/{key}", s3.bucket) };
    let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let hash = body.map_or(EMPTY_SHA, |(_, _, h)| h);
    let auth = sign_v4(method, &host, &path, query, &[], hash, &amz_date, &s3.region, &s3.access_key, &s3.secret_key);
    let mut url = format!("{}://{host}{}", base.scheme(), uri_encode(&path, true));
    if !query.is_empty() {
        let q: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", uri_encode(k, false), uri_encode(v, false))).collect();
        url.push('?');
        url.push_str(&q.join("&"));
    }
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut req = s3_client()
        .request(method, url)
        .timeout(timeout)
        .header("x-amz-date", &amz_date)
        .header("x-amz-content-sha256", hash)
        .header("authorization", auth);
    if let Some((path, len, _)) = body {
        let file = tokio::fs::File::open(path).await.map_err(|e| e.to_string())?;
        let stream = futures_util::stream::unfold(file, |mut f| async move {
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 1 << 20];
            match f.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((Ok::<_, std::io::Error>(buf), f))
                }
                Err(e) => Some((Err(e), f)),
            }
        });
        req = req.header("content-length", len).body(reqwest::Body::wrap_stream(stream));
    }
    let res = req.send().await.map_err(|e| format!("S3: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        return Err(format!("S3 {status}: {}", text.chars().take(300).collect::<String>()));
    }
    Ok(res)
}

/// An S3 (and R2) PUT accepts up to 5 GiB. Anything larger would need multipart (not implemented).
const S3_MAX_PUT: u64 = 5 << 30;

async fn upload(s3: &S3, name: &str, dir: &Path) -> Result<(), String> {
    let m = read_manifest(dir)?;
    for (part, bytes) in [(DB_FILE, m.db.bytes), (FILES_FILE, m.files.bytes)] {
        if bytes > S3_MAX_PUT {
            return Err(format!("{part} is {bytes} B: S3 accepts up to 5 GiB per object without multipart (not implemented); the local backup was still kept"));
        }
    }
    s3_request(s3, "PUT", &format!("{}{name}/{DB_FILE}", s3.prefix), &[], Some((&dir.join(DB_FILE), m.db.bytes, &m.db.sha256))).await?;
    s3_request(s3, "PUT", &format!("{}{name}/{FILES_FILE}", s3.prefix), &[], Some((&dir.join(FILES_FILE), m.files.bytes, &m.files.sha256))).await?;
    let mp = dir.join(MANIFEST_FILE);
    let mpart = sha256_file(&mp)?;
    // The manifest last: a backup without a manifest in S3 is not complete.
    s3_request(s3, "PUT", &format!("{}{name}/{MANIFEST_FILE}", s3.prefix), &[], Some((&mp, mpart.bytes, &mpart.sha256))).await?;
    Ok(())
}

pub(crate) fn xml_values(text: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(a) = rest.find(&open) {
        let after = &rest[a + open.len()..];
        let Some(b) = after.find(&close) else { break };
        out.push(after[..b].replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'"));
        rest = &after[b + close.len()..];
    }
    out
}

/// Complete backups (with a manifest) in S3, newest to oldest.
pub async fn s3_names(s3: &S3) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut q = vec![("list-type".to_string(), "2".to_string()), ("prefix".to_string(), s3.prefix.clone())];
        if let Some(t) = &token {
            q.push(("continuation-token".to_string(), t.clone()));
        }
        let text = s3_request(s3, "GET", "", &q, None).await?.text().await.map_err(|e| e.to_string())?;
        for key in xml_values(&text, "Key") {
            if let Some(rest) = key.strip_prefix(&s3.prefix)
                && let Some(name) = rest.strip_suffix(&format!("/{MANIFEST_FILE}"))
                && valid_name(name)
            {
                names.push(name.to_string());
            }
        }
        token = xml_values(&text, "NextContinuationToken").into_iter().next();
        if token.is_none() || xml_values(&text, "IsTruncated").first().map(String::as_str) != Some("true") {
            break;
        }
    }
    names.sort();
    names.reverse();
    Ok(names)
}

/// Downloads a backup from S3 to `cfg.dir/NAME` (to restore or verify it).
pub async fn download(s3: &S3, name: &str, cfg: &Config) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err("invalid backup name".into());
    }
    let tmp = cfg.dir.join(format!("{name}.partial"));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    for part in [MANIFEST_FILE, DB_FILE, FILES_FILE] {
        let res = s3_request(s3, "GET", &format!("{}{name}/{part}", s3.prefix), &[], None).await?;
        let mut out = tokio::fs::File::create(tmp.join(part)).await.map_err(|e| e.to_string())?;
        let mut stream = res.bytes_stream();
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;
        while let Some(chunk) = stream.next().await {
            out.write_all(&chunk.map_err(|e| e.to_string())?).await.map_err(|e| e.to_string())?;
        }
        out.sync_all().await.map_err(|e| e.to_string())?;
    }
    // Verified before replacing anything: a half-finished download never overwrites a local copy.
    match verify(&tmp, cfg).await {
        Ok(m) if m.name == name => {}
        Ok(m) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("the S3 manifest of {name} says {:?}", m.name));
        }
        Err(err) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("downloaded from S3: {err}"));
        }
    }
    let done = cfg.dir.join(name);
    let aside = cfg.dir.join(format!("{name}.replaced.partial"));
    let had = done.exists();
    if had {
        let _ = std::fs::remove_dir_all(&aside);
        std::fs::rename(&done, &aside).map_err(|e| e.to_string())?;
    }
    if let Err(e) = std::fs::rename(&tmp, &done) {
        if had {
            let _ = std::fs::rename(&aside, &done);
        }
        return Err(e.to_string());
    }
    if had {
        let _ = std::fs::remove_dir_all(&aside);
    }
    Ok(done)
}

/// A name in `cfg.dir`, a path to a backup directory, or `latest`.
pub fn resolve(cfg: &Config, which: &str) -> Result<PathBuf, String> {
    if which == "latest" {
        return list_local(cfg)?
            .first()
            .map(|m| cfg.dir.join(&m.name))
            .ok_or_else(|| format!("no backups in {}", cfg.dir.display()));
    }
    let p = PathBuf::from(which);
    if p.join(MANIFEST_FILE).is_file() {
        return Ok(p);
    }
    let p = cfg.dir.join(which);
    if p.join(MANIFEST_FILE).is_file() {
        return Ok(p);
    }
    Err(format!("backup {which} not found (neither as a path nor in {})", cfg.dir.display()))
}

// ---------------------------------------------------------------- scheduling

/// A slot with no heartbeat for this long belongs to a replica that died: another one takes it over.
const LEASE_SECS: i64 = 600;

/// The last `cron` slot that has already passed, if it was within the last 24 h.
fn last_due(cron: &CronExpr, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let mut at = cron.next_after(now - chrono::Duration::hours(24))?;
    if at > now {
        return None;
    }
    while let Some(next) = cron.next_after(at) {
        if next > now {
            break;
        }
        at = next;
    }
    Some(at)
}

/// Claims slot `slot`: if nobody holds it, or if whoever held it stopped sending heartbeats (it crashed
/// mid-run, a deploy). A finished slot (successful or not) is not repeated.
async fn claim_slot(pool: &PgPool, slot: DateTime<Utc>) -> Result<bool, String> {
    sqlx::query(
        "INSERT INTO backup_runs (slot, status, started_at, heartbeat_at) VALUES ($1, 'running', now(), now()) \
         ON CONFLICT (slot) DO UPDATE SET status = 'running', started_at = now(), heartbeat_at = now(), \
             error = 'taken over: the previous replica stopped sending heartbeats' \
         WHERE backup_runs.status = 'running' \
           AND backup_runs.heartbeat_at < now() - make_interval(secs => $2)",
    )
    .bind(slot)
    .bind(LEASE_SECS as f64)
    .execute(pool)
    .await
    .map(|r| r.rows_affected() == 1)
    .map_err(|e| e.to_string())
}

/// With `VITRAL_BACKUP_CRON`, an engine with a worker takes a backup on every slot. Among replicas, only one
/// claims the slot (`backup_runs`, key = the slot's minute), with a heartbeat every minute.
///
/// A slot that did not run because the engine was down (or because the replica that claimed it died)
/// runs at startup or on the next check, if it was within the last 24 h. That way a restart at
/// cron time does not skip the day's backup.
pub fn spawn(pool: PgPool, target: Target, cfg: Config, mut cancel: tokio::sync::watch::Receiver<bool>) {
    let Some(expr) = cfg.cron.clone() else { return };
    let Ok(cron) = CronExpr::parse(&expr) else { return };
    tokio::spawn(async move {
        loop {
            if let Some(slot) = last_due(&cron, Utc::now()) {
                match claim_slot(&pool, slot).await {
                    Ok(true) => run_slot(&pool, &target, &cfg, slot).await,
                    Ok(false) => {}
                    Err(err) => eprintln!("backup: could not claim slot {slot}: {err}"),
                }
            }
            // Until the next slot, checking every 5 min for abandoned slots.
            let now = Utc::now();
            let next = cron.next_after(now).unwrap_or(now + chrono::Duration::hours(1));
            let wait = (next - now).to_std().unwrap_or_default().min(std::time::Duration::from_secs(300));
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() { return; }
                }
                _ = tokio::time::sleep(wait + std::time::Duration::from_millis(50)) => {}
            }
        }
    });
}

async fn run_slot(pool: &PgPool, target: &Target, cfg: &Config, slot: DateTime<Utc>) {
    let beat = {
        let pool = pool.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            tick.tick().await;
            loop {
                tick.tick().await;
                let _ = sqlx::query("UPDATE backup_runs SET heartbeat_at = now() WHERE slot = $1 AND status = 'running'")
                    .bind(slot)
                    .execute(&pool)
                    .await;
            }
        })
    };
    let started = std::time::Instant::now();
    let out = run(pool, target, cfg).await;
    beat.abort();
    let (status, name, error) = match &out {
        Ok(m) => {
            eprintln!(
                "backup {} done in {:.1}s: database {} B, {} files{}",
                m.name,
                started.elapsed().as_secs_f64(),
                m.db.bytes,
                m.files.count,
                if m.files.missing > 0 { format!(" ({} missing on disk)", m.files.missing) } else { String::new() }
            );
            ("ok", Some(m.name.clone()), None)
        }
        Err(err) => {
            eprintln!("backup failed: {err}");
            ("failed", None, Some(err.clone()))
        }
    };
    let _ = sqlx::query("UPDATE backup_runs SET status = $2, name = $3, error = $4, finished_at = now() WHERE slot = $1")
        .bind(slot)
        .bind(status)
        .bind(name)
        .bind(error)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM backup_runs WHERE slot < now() - interval '90 days'").execute(pool).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_in_creation_order_and_are_valid() {
        let dir = std::env::temp_dir().join(format!("vitral-names-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = Utc::now();
        let mut names = Vec::new();
        for _ in 0..12 {
            let n = new_name(&dir, at);
            std::fs::create_dir(dir.join(&n)).unwrap();
            names.push(n);
        }
        let _ = std::fs::remove_dir_all(&dir);
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(sorted, names, "text order is creation order (…-0009 < …-0010)");
        assert!(names.iter().all(|n| valid_name(n)));
        for bad in ["vitral-../x", "/etc", "vitral-a/b", "other-1", "vitral-a.b"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn prune_counts_only_complete_backups() {
        let l = |v: &[(&str, bool)]| v.iter().map(|(n, c)| (n.to_string(), *c)).collect::<Vec<_>>();
        // Newest to oldest; keep = 2.
        assert_eq!(to_prune(&l(&[("e", true), ("d", true), ("c", true), ("b", true)]), 2), vec!["c", "b"]);
        // Newer incomplete backups do not cause complete ones to be deleted.
        assert_eq!(to_prune(&l(&[("e", false), ("d", false), ("c", true), ("b", true), ("a", true)]), 2), vec!["a"]);
        assert!(to_prune(&l(&[("a", true)]), 0).is_empty(), "keep 0 still keeps one");
    }

    #[test]
    fn last_due_slot() {
        let cron = CronExpr::parse("0 9 * * *").unwrap();
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        assert_eq!(last_due(&cron, at("2026-10-18T15:00:00Z")), Some(at("2026-10-18T09:00:00Z")));
        assert_eq!(last_due(&cron, at("2026-10-18T08:59:00Z")), Some(at("2026-10-17T09:00:00Z")));
        let weekly = CronExpr::parse("0 9 * * 1").unwrap();
        // Monday the 12th; by Sunday the 18th more than 24 h have passed.
        assert_eq!(last_due(&weekly, at("2026-10-18T15:00:00Z")), None);
    }

    #[test]
    fn presigned_url_matches_aws_example() {
        // "Authenticating Requests: Using Query Parameters (AWS Signature Version 4)".
        let q = presign_query(
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            &[],
            "20130524T000000Z",
            86400,
            "us-east-1",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
        assert!(q.ends_with("X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"), "{q}");
    }

    /// The "GET Object" example from the S3 SigV4 documentation.
    #[test]
    fn sigv4_signature_matches_aws_example() {
        let auth = sign_v4(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            &[],
            &[("Range".into(), "bytes=0-9".into())],
            EMPTY_SHA,
            "20130524T000000Z",
            "us-east-1",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
        assert!(auth.ends_with("Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"), "{auth}");
        assert!(auth.contains("SignedHeaders=host;range;x-amz-content-sha256;x-amz-date"));
    }

    #[test]
    fn password_is_not_in_the_url() {
        let (url, pw) = split_password("postgres://u:p%40ss@db:5432/app?sslmode=require").unwrap();
        assert_eq!(pw.as_deref(), Some("p@ss"));
        assert!(!url.contains("p%40ss") && url.contains("sslmode=require"), "{url}");
    }

    #[test]
    fn list_objects_xml() {
        let x = "<ListBucketResult><Contents><Key>vitral/vitral-1/manifest.json</Key></Contents><Contents><Key>a&amp;b</Key></Contents><IsTruncated>false</IsTruncated></ListBucketResult>";
        assert_eq!(xml_values(x, "Key"), vec!["vitral/vitral-1/manifest.json", "a&b"]);
    }

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("vitral-{label}-{}-{:08x}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    struct Rm(PathBuf);
    impl Drop for Rm {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_zip(path: &Path, files: &[(&str, &[u8])]) {
        use zip::write::SimpleFileOptions;
        let file = std::fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(file));
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in files {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(bytes).unwrap();
        }
        zw.finish().unwrap().flush().unwrap();
    }

    #[cfg(target_os = "linux")]
    fn euid_is_root() -> bool {
        // `Uid:` real, effective, saved, fs. chmod does not stop an effective uid of 0.
        std::fs::read_to_string("/proc/self/status").ok().and_then(|text| {
            text.lines()
                .find(|line| line.starts_with("Uid:"))
                .and_then(|line| line.split_whitespace().nth(2))
                .map(|euid| euid == "0")
        }).unwrap_or(false)
    }

    #[test]
    fn zip_skips_incoming_and_restore_area() {
        let dir = scratch("zip");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/a"), b"a").unwrap();
        std::fs::create_dir_all(root.join("incoming")).unwrap();
        std::fs::write(root.join("incoming/b.part"), b"b").unwrap();
        let old = root.join(RESTORE_DIR).join("before-restore-old").join("blobs");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("old"), b"old").unwrap();
        std::fs::write(root.join(RESTORE_DIR).join(SWAP_MARKER), b"phase: moving-in\n").unwrap();
        let out = dir.join("files.zip");
        assert_eq!(zip_files(&root, &out).unwrap(), 1);
        let archive = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let names: Vec<_> = archive.file_names().map(str::to_string).collect();
        assert_eq!(names, vec!["blobs/a".to_string()]);
    }

    #[test]
    fn zip_with_reserved_path_does_not_touch_root() {
        let dir = scratch("reserved-zip");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/keep"), b"keep").unwrap();
        let zip_path = dir.join("files.zip");
        write_zip(&zip_path, &[(".vitral-restore/evil", b"no"), ("blobs/a", b"a")]);
        let err = stage_archive(&root, &zip_path).unwrap_err();
        assert!(err.contains("reserved"), "{err}");
        assert_eq!(std::fs::read(root.join("blobs/keep")).unwrap(), b"keep");
        assert!(!root.join(RESTORE_DIR).exists(), "the failed extraction does not leave the area behind");
        assert_eq!(std::fs::read_dir(&root).unwrap().flatten().count(), 1);
    }

    #[test]
    fn populates_root_that_did_not_exist() {
        let dir = scratch("missing-root");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        let zip_path = dir.join("files.zip");
        write_zip(&zip_path, &[("blobs/a", b"a")]);
        let staged = stage_archive(&root, &zip_path).unwrap();
        assert!(staged.created_root);
        assert_eq!(staged.files, 1);
        let previous = swap_file_root(&root, &staged.staging).unwrap();
        assert!(previous.is_none(), "there was no tree to keep");
        assert_eq!(std::fs::read(root.join("blobs/a")).unwrap(), b"a");
        let incoming = root.join("incoming");
        assert!(incoming.is_dir());
        assert_eq!(std::fs::read_dir(&incoming).unwrap().flatten().count(), 0);
        assert!(!root.join(RESTORE_DIR).exists());
    }

    #[test]
    fn half_finished_swap_marker_touches_nothing() {
        let dir = scratch("marker");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/keep"), b"keep").unwrap();
        let reserved = root.join(RESTORE_DIR);
        std::fs::create_dir_all(reserved.join("restore-partial")).unwrap();
        std::fs::write(reserved.join("restore-partial").join("new"), b"new").unwrap();
        std::fs::write(
            reserved.join(SWAP_MARKER),
            b"phase: moving-aside\nextracted: /tmp/extracted\nprevious: /tmp/previous\n",
        ).unwrap();
        let err = begin_staging(&root).unwrap_err();
        assert!(err.contains("half-finished"), "{err}");
        assert!(err.contains("/tmp/extracted"), "{err}");
        assert!(err.contains("/tmp/previous"), "{err}");
        assert!(err.contains("Delete the marker and restore again"), "{err}");
        assert!(err.contains("Nothing was touched"), "{err}");
        assert_eq!(std::fs::read(root.join("blobs/keep")).unwrap(), b"keep");
        assert!(reserved.join(SWAP_MARKER).is_file());
        assert!(reserved.join("restore-partial").join("new").is_file());
    }

    #[test]
    fn swap_rejects_staging_outside_root() {
        let dir = scratch("outside");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/keep"), b"keep").unwrap();
        let staging = dir.join("other");
        std::fs::create_dir_all(staging.join("blobs")).unwrap();
        std::fs::write(staging.join("blobs/new"), b"new").unwrap();
        let err = swap_file_root(&root, &staging).unwrap_err();
        assert!(err.contains(RESTORE_DIR), "{err}");
        assert_eq!(std::fs::read(root.join("blobs/keep")).unwrap(), b"keep");
        assert!(staging.join("blobs/new").is_file());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn swap_does_not_rename_root_even_if_parent_is_read_only() {
        if euid_is_root() {
            eprintln!("test skipped: running as root, so chmod does not restrict");
            return;
        }
        let parent = scratch("mount");
        let root = parent.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/old"), b"old").unwrap();
        std::fs::write(root.join("note"), b"note").unwrap();
        std::fs::create_dir_all(root.join("incoming")).unwrap();
        std::fs::write(root.join("incoming/half.part"), b"half").unwrap();
        // What an earlier interrupted restore left behind: it is neither moved nor packed.
        let leftover = root.join(RESTORE_DIR).join("before-restore-old");
        std::fs::create_dir_all(leftover.join("blobs")).unwrap();
        std::fs::write(leftover.join("blobs/café"), b"cafe").unwrap();
        let reserved = root.join(RESTORE_DIR);
        let staging = reserved.join("restore-test");
        std::fs::create_dir_all(staging.join("blobs")).unwrap();
        std::fs::write(staging.join("blobs/new"), b"new").unwrap();
        std::fs::create_dir(staging.join("incoming")).unwrap();

        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        struct Reset {
            path: PathBuf,
            mode: u32,
        }
        impl Drop for Reset {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
        let ino = std::fs::metadata(&root).unwrap().ino();
        let mode = std::fs::metadata(&parent).unwrap().permissions().mode();
        let _reset = Reset { path: parent.clone(), mode };
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
        let denied = std::fs::rename(&root, parent.join("moved")).unwrap_err();
        assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied, "{denied}");
        assert!(std::fs::create_dir(parent.join("sibling")).is_err());
        std::fs::write(root.join(".probe"), b"ok").unwrap();
        std::fs::remove_file(root.join(".probe")).unwrap();

        let previous = swap_file_root(&root, &staging).unwrap().expect("there were files to move aside");
        assert_eq!(std::fs::metadata(&root).unwrap().ino(), ino, "FILE_ROOT is still the same directory");
        assert!(previous.starts_with(&reserved));
        assert!(previous.file_name().unwrap().to_string_lossy().starts_with("before-restore-"));
        assert_ne!(previous, leftover);
        assert_eq!(std::fs::read(root.join("blobs/new")).unwrap(), b"new");
        assert!(!root.join("blobs/old").exists());
        assert!(!root.join("note").exists());
        assert_eq!(std::fs::read_dir(root.join("incoming")).unwrap().flatten().count(), 0);
        assert_eq!(std::fs::read(previous.join("blobs/old")).unwrap(), b"old");
        assert_eq!(std::fs::read(previous.join("note")).unwrap(), b"note");
        assert_eq!(std::fs::read(previous.join("incoming/half.part")).unwrap(), b"half");
        assert_eq!(std::fs::read(leftover.join("blobs/café")).unwrap(), b"cafe");
        assert!(!staging.exists());
        assert!(!reserved.join(SWAP_MARKER).exists());
        // The parent is not writable: the zip goes to a temporary location.
        let out = std::env::temp_dir().join(format!("vitral-zip-out-{}-{:08x}", std::process::id(), rand::random::<u32>()));
        let zipped = zip_files(&root, &out);
        let _ = std::fs::remove_file(&out);
        assert_eq!(
            zipped.unwrap(),
            1,
            "only the new blob: not the previous tree, not incoming, not what was already there"
        );
    }

    #[test]
    fn marker_stores_absolute_paths() {
        let rel = Path::new("data/files");
        let abs = absolute_root(rel).unwrap();
        assert!(abs.is_absolute(), "{abs:?}");
        assert!(abs.ends_with(rel), "{abs:?}");

        let dir = scratch("marker-abs");
        let _rm = Rm(dir.clone());
        let root = absolute_root(&dir.join("files")).unwrap();
        assert!(root.is_absolute());
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/old"), b"old").unwrap();
        let reserved = root.join(RESTORE_DIR);
        let staging = reserved.join("restore-test");
        std::fs::create_dir_all(staging.join("blobs")).unwrap();
        std::fs::write(staging.join("blobs/new"), b"new").unwrap();
        std::fs::create_dir(staging.join("incoming")).unwrap();
        let slot = reserved.join("before-restore-test");
        std::fs::create_dir(&slot).unwrap();
        write_marker(&reserved, PHASE_ASIDE, &staging, Some(&slot)).unwrap();
        let text = std::fs::read_to_string(reserved.join(SWAP_MARKER)).unwrap();
        assert_eq!(
            text,
            format!("phase: moving-aside\nextracted: {}\nprevious: {}\n", staging.display(), slot.display()),
        );
        assert!(Path::new(text.lines().nth(1).unwrap().strip_prefix("extracted: ").unwrap()).is_absolute(), "{text}");
        assert!(Path::new(text.lines().nth(2).unwrap().strip_prefix("previous: ").unwrap()).is_absolute(), "{text}");
        std::fs::remove_file(reserved.join(SWAP_MARKER)).unwrap();
        std::fs::remove_dir(&slot).unwrap();
        let previous = swap_file_root(&root, &staging).unwrap().unwrap();
        assert!(previous.is_absolute());
        assert_eq!(std::fs::read(root.join("blobs/new")).unwrap(), b"new");
        assert_eq!(std::fs::read(previous.join("blobs/old")).unwrap(), b"old");
    }

    #[test]
    fn new_restore_keeps_interrupted_extract() {
        let dir = scratch("keep-extract");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/old"), b"old").unwrap();
        let reserved = root.join(RESTORE_DIR);
        let leftover = reserved.join("restore-interrupted");
        std::fs::create_dir_all(leftover.join("blobs")).unwrap();
        std::fs::write(leftover.join("blobs/copy"), b"copy").unwrap();
        std::fs::create_dir_all(reserved.join("before-restore-old").join("blobs")).unwrap();
        std::fs::write(reserved.join(SWAP_MARKER), b"not a directory").unwrap();
        assert_eq!(leftover_extracts(&reserved), vec![leftover.clone()]);
        std::fs::remove_file(reserved.join(SWAP_MARKER)).unwrap();
        let zip_path = dir.join("files.zip");
        write_zip(&zip_path, &[("blobs/new", b"new")]);
        let staged = stage_archive(&root, &zip_path).unwrap();
        assert_ne!(staged.staging, leftover);
        let previous = swap_file_root(&root, &staged.staging).unwrap().unwrap();
        assert_eq!(std::fs::read(root.join("blobs/new")).unwrap(), b"new");
        assert_eq!(std::fs::read(previous.join("blobs/old")).unwrap(), b"old");
        assert_eq!(std::fs::read(leftover.join("blobs/copy")).unwrap(), b"copy");
        assert_eq!(leftover_extracts(&reserved), vec![leftover]);
    }

    /// Half-finished `moving-aside`: `blobs/` is still in the root and `incoming/` is already in `aside`.
    /// Deleting `SWAP` and extracting again does not nest the tree (an `mv` into an existing `blobs/` would).
    #[test]
    fn deleting_marker_while_moving_aside_does_not_nest_tree() {
        let dir = scratch("reentry");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/old"), b"old").unwrap();
        let reserved = root.join(RESTORE_DIR);
        let aside = reserved.join("before-restore-partial");
        std::fs::create_dir_all(aside.join("incoming")).unwrap();
        std::fs::write(aside.join("incoming/half.part"), b"half").unwrap();
        let extracted = reserved.join("restore-partial");
        std::fs::create_dir_all(extracted.join("blobs")).unwrap();
        std::fs::write(extracted.join("blobs/backup"), b"backup").unwrap();
        std::fs::create_dir(extracted.join("incoming")).unwrap();
        std::fs::write(
            reserved.join(SWAP_MARKER),
            format!("phase: moving-aside\nextracted: {}\nprevious: {}\n", extracted.display(), aside.display()),
        )
        .unwrap();
        std::fs::remove_file(reserved.join(SWAP_MARKER)).unwrap();
        let zip_path = dir.join("files.zip");
        write_zip(&zip_path, &[("blobs/new", b"new")]);
        let staged = stage_archive(&root, &zip_path).unwrap();
        assert_ne!(staged.staging, extracted);
        let previous = swap_file_root(&root, &staged.staging).unwrap().expect("there were files to move aside");
        assert_eq!(std::fs::read(root.join("blobs/new")).unwrap(), b"new");
        assert!(!root.join("blobs/old").exists());
        assert!(!root.join("blobs/backup").exists());
        assert!(!root.join("blobs/blobs").exists(), "does not nest the new tree inside the old one");
        assert_eq!(std::fs::read_dir(root.join("blobs")).unwrap().flatten().count(), 1);
        assert_eq!(std::fs::read(previous.join("blobs/old")).unwrap(), b"old");
        assert!(previous.starts_with(&reserved) && previous != aside);
        assert_eq!(std::fs::read(aside.join("incoming/half.part")).unwrap(), b"half");
        assert_eq!(std::fs::read(extracted.join("blobs/backup")).unwrap(), b"backup");
        assert!(extracted.join("incoming").is_dir());
        assert!(!reserved.join(SWAP_MARKER).exists());
    }

    /// Half-finished `moving-in`: part of the new tree is already in the root and the old one, complete, is in
    /// `aside`. Restoring again moves aside whatever is in the root and places a fresh extract.
    #[test]
    fn deleting_marker_while_moving_in_places_fresh_tree() {
        let dir = scratch("reentry-in");
        let _rm = Rm(dir.clone());
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        std::fs::write(root.join("blobs/partial"), b"partial").unwrap();
        let reserved = root.join(RESTORE_DIR);
        let aside = reserved.join("before-restore-complete");
        std::fs::create_dir_all(aside.join("blobs")).unwrap();
        std::fs::write(aside.join("blobs/old"), b"old").unwrap();
        let extracted = reserved.join("restore-partial");
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(extracted.join("note"), b"note").unwrap();
        std::fs::write(
            reserved.join(SWAP_MARKER),
            format!("phase: moving-in\nextracted: {}\nprevious: {}\n", extracted.display(), aside.display()),
        )
        .unwrap();
        std::fs::remove_file(reserved.join(SWAP_MARKER)).unwrap();
        let zip_path = dir.join("files.zip");
        write_zip(&zip_path, &[("blobs/new", b"new")]);
        let staged = stage_archive(&root, &zip_path).unwrap();
        let previous = swap_file_root(&root, &staged.staging).unwrap().unwrap();
        assert_eq!(std::fs::read(root.join("blobs/new")).unwrap(), b"new");
        assert!(!root.join("blobs/partial").exists());
        assert!(!root.join("blobs/old").exists());
        assert!(!root.join("blobs/blobs").exists());
        assert_eq!(std::fs::read(previous.join("blobs/partial")).unwrap(), b"partial");
        assert_eq!(std::fs::read(aside.join("blobs/old")).unwrap(), b"old");
        assert_eq!(std::fs::read(extracted.join("note")).unwrap(), b"note");
        assert!(previous.starts_with(&reserved) && previous != aside);
        assert!(!reserved.join(SWAP_MARKER).exists());
    }
}
