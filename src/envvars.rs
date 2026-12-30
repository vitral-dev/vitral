//! Scene environment variables: `process.env` in queries, mutations, actions, and
//! httpActions.
//!
//! Two sources:
//! - The container: `VITRAL_ENV_FOO=x` arrives as `process.env.FOO`. It is read at startup (changing it
//!   requires restarting the container, like any other container variable).
//! - The `env_vars` table, encrypted with `VITRAL_MASTER_KEY` (ChaCha20-Poly1305, the name as
//!   associated data). `vitral env set/unset` (or `PUT/DELETE /admin/env/{name}`) changes it and notifies with
//!   `NOTIFY vitral_env`: each replica re-reads it without a restart (and checks it every 30 s in case
//!   a notification was lost).
//!
//! Precedence: the table wins. The container provides the deployment values; the table is the layer
//! that can be changed live (CLI today, dashboard later). `vitral env unset` falls back to the
//! container value. `vitral env list` says where each one comes from.
//!
//! Values do not go out to any client (only the scene sees them), are not written to logs (see
//! `Snapshot::redact`), and are not included in `vitral export`. A `pg_dump` carries the table encrypted: without the
//! key it cannot be read.

use std::collections::BTreeMap;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use sqlx::PgPool;

pub const PREFIX: &str = "VITRAL_ENV_";
pub const KEY_VAR: &str = "VITRAL_MASTER_KEY";
pub const CHANNEL: &str = "vitral_env";

/// Limits: 512 variables, 512 KiB in total (names + values), a name of at most 256
/// characters that starts with a letter and contains only letters, digits and `_`, a value of at most 8 KiB.
pub const MAX_VARS: usize = 512;
pub const MAX_TOTAL_BYTES: usize = 512 * 1024;
pub const MAX_NAME_LEN: usize = 256;
pub const MAX_VALUE_BYTES: usize = 8 * 1024;
/// A shorter value is not masked in logs (it would mask common words like `true`).
pub const REDACT_MIN_LEN: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Container,
    Table,
    /// The table overrides a container variable with the same name.
    TableOverContainer,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Table => "table",
            Self::TableOverContainer => "table (overrides container)",
        }
    }
}

/// A version of `process.env`.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Bumped each time `process.env` changes in this process (`Scenes::install_env`).
    pub generation: u64,
    /// The table's `env_version.v` when it was read.
    pub version: i64,
    /// JSON text of the object, already as a JS string literal for the template.
    pub json: String,
    pub js_literal: String,
    pub vars: BTreeMap<String, (String, Source)>,
    /// Values to mask in logs, longest first.
    redact: Vec<String>,
}

impl Default for Snapshot {
    fn default() -> Self {
        compose(BTreeMap::new(), BTreeMap::new(), 0)
    }
}

impl Snapshot {
    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }

    /// Masks any variable value that appears in `text`.
    pub fn redact(&self, text: &str) -> String {
        if self.redact.is_empty() {
            return text.to_string();
        }
        let mut out = text.to_string();
        for value in &self.redact {
            if out.contains(value.as_str()) {
                out = out.replace(value.as_str(), "[redacted]");
            }
        }
        out
    }
}

/// Merges container and table (the table wins).
/// What `logged` masks: the current `process.env` of each live engine in the process (one in
/// production; several in tests), keyed by `Scenes` id.
static LOGGED: std::sync::RwLock<Vec<(u64, std::sync::Arc<Snapshot>)>> = std::sync::RwLock::new(Vec::new());

pub fn install_redaction(owner: u64, snapshot: Option<std::sync::Arc<Snapshot>>) {
    let mut all = LOGGED.write().unwrap_or_else(|e| e.into_inner());
    all.retain(|(id, _)| *id != owner);
    if let Some(snapshot) = snapshot {
        all.push((owner, snapshot));
    }
}

/// Text from a function (error, message) headed for the engine log or the database, without variable
/// values.
pub fn logged(text: &str) -> String {
    let all = LOGGED.read().unwrap_or_else(|e| e.into_inner());
    let mut out = std::borrow::Cow::Borrowed(text);
    for (_, snapshot) in all.iter() {
        if !snapshot.redact.is_empty() {
            out = std::borrow::Cow::Owned(snapshot.redact(&out));
        }
    }
    out.into_owned()
}

pub fn compose(container: BTreeMap<String, String>, table: BTreeMap<String, String>, version: i64) -> Snapshot {
    let mut vars: BTreeMap<String, (String, Source)> =
        container.into_iter().map(|(k, v)| (k, (v, Source::Container))).collect();
    for (k, v) in table {
        let source = if vars.contains_key(&k) { Source::TableOverContainer } else { Source::Table };
        vars.insert(k, (v, source));
    }
    let object: serde_json::Map<String, serde_json::Value> =
        vars.iter().map(|(k, (v, _))| (k.clone(), serde_json::Value::String(v.clone()))).collect();
    let json = serde_json::Value::Object(object).to_string();
    let js_literal = serde_json::to_string(&json).unwrap_or_else(|_| "\"{}\"".into());
    let mut redact: Vec<String> = vars
        .values()
        .map(|(v, _)| v.clone())
        .filter(|v| v.len() >= REDACT_MIN_LEN)
        .collect();
    redact.sort_by_key(|v| std::cmp::Reverse(v.len()));
    redact.dedup();
    Snapshot { generation: 0, version, json, js_literal, vars, redact }
}

pub fn validate_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let ok_first = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    if !ok_first || name.len() > MAX_NAME_LEN || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!(
            "invalid variable name: {name:?} (must start with a letter; only letters, digits, and _; up to {MAX_NAME_LEN})"
        ));
    }
    Ok(())
}

pub fn validate_value(name: &str, value: &str) -> Result<(), String> {
    if value.len() > MAX_VALUE_BYTES {
        return Err(format!("{name}: the value exceeds {MAX_VALUE_BYTES} bytes"));
    }
    Ok(())
}

/// The process's `VITRAL_ENV_*`. An invalid name is warned about and skipped.
pub fn container_vars() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        let Some(k) = k.to_str() else { continue };
        let Some(name) = k.strip_prefix(PREFIX) else { continue };
        let Some(v) = v.to_str() else {
            eprintln!("env: {k} is not UTF-8; ignored");
            continue;
        };
        if let Err(err) = validate_name(name).and_then(|_| validate_value(name, v)) {
            eprintln!("env: {k}: {err}; ignored");
            continue;
        }
        out.insert(name.to_string(), v.to_string());
    }
    out
}

/// `VITRAL_MASTER_KEY` as read: `Ok(None)` if it is not set, the error if it is malformed. An engine
/// keeps the one of its startup in `AuthAdminConfig::master_key`.
pub type MasterKey = Result<Option<[u8; 32]>, String>;

/// The `VITRAL_MASTER_KEY` key of the environment: 32 bytes in hex (64 characters) or base64.
pub fn master_key() -> MasterKey {
    let Ok(raw) = std::env::var(KEY_VAR) else { return Ok(None) };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    parse_key(raw).map(Some)
}

pub fn parse_key(raw: &str) -> Result<[u8; 32], String> {
    let bytes = if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        (0..32).map(|i| u8::from_str_radix(&raw[2 * i..2 * i + 2], 16).unwrap_or(0)).collect::<Vec<u8>>()
    } else {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(raw)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw))
            .map_err(|_| format!("{KEY_VAR}: expected 32 bytes as hex (64 characters) or base64"))?
    };
    bytes.try_into().map_err(|_| format!("{KEY_VAR}: the key must be 32 bytes"))
}

/// A new key (`vitral env keygen`), in hex.
pub fn new_key_hex() -> String {
    let key: [u8; 32] = rand::random();
    key.iter().map(|b| format!("{b:02x}")).collect()
}

fn cipher(key: &[u8; 32]) -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(Key::from_slice(key))
}

/// (nonce, ciphertext). The name goes in as associated data: a value copied to another row does not decrypt.
pub fn encrypt(key: &[u8; 32], name: &str, value: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    let nonce: [u8; 12] = rand::random();
    let ct = cipher(key)
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: value.as_bytes(), aad: name.as_bytes() })
        .map_err(|_| "could not encrypt".to_string())?;
    Ok((nonce.to_vec(), ct))
}

pub fn decrypt(key: &[u8; 32], name: &str, nonce: &[u8], ct: &[u8]) -> Result<String, String> {
    if nonce.len() != 12 {
        return Err(format!("invalid {name}: nonce"));
    }
    let plain = cipher(key)
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: name.as_bytes() })
        .map_err(|_| format!("could not decrypt {name}: did {KEY_VAR} change?"))?;
    String::from_utf8(plain).map_err(|_| format!("{name}: the value is not UTF-8"))
}

/// A `set` error that is the caller's fault (count or size caps), not the engine's.
pub fn is_limit_error(err: &str) -> bool {
    err.starts_with("more than ") || err.starts_with("variables exceed ")
}

pub async fn version(pool: &PgPool) -> Result<i64, String> {
    sqlx::query_scalar("SELECT coalesce((SELECT v FROM env_version WHERE id), 0)::bigint")
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

/// Reads and decrypts the table. Rows without a key (or with a different key) are an error: starting without those
/// variables would silently break the scene. With the key of the environment: only without an engine.
pub async fn load_table(pool: &PgPool) -> Result<(BTreeMap<String, String>, i64), String> {
    load_table_with(pool, master_key()?).await
}

/// `load_table` with the given key (`None`: no `VITRAL_MASTER_KEY`).
pub async fn load_table_with(
    pool: &PgPool,
    key: Option<[u8; 32]>,
) -> Result<(BTreeMap<String, String>, i64), String> {
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    let version: i64 = sqlx::query_scalar("SELECT coalesce((SELECT v FROM env_version WHERE id), 0)::bigint")
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    let rows: Vec<(String, Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT name, nonce, value FROM env_vars ORDER BY name")
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    let mut out = BTreeMap::new();
    if rows.is_empty() {
        return Ok((out, version));
    }
    let key = key.ok_or_else(|| {
        format!("there are {} encrypted variables in env_vars and {KEY_VAR} is missing", rows.len())
    })?;
    for (name, nonce, ct) in rows {
        let value = decrypt(&key, &name, &nonce, &ct)?;
        out.insert(name, value);
    }
    Ok((out, version))
}

/// Container + table, as the scene sees it, with the key of the environment. Only for what runs
/// without an engine (the CLI); an engine uses [`load_as`].
pub async fn load(pool: &PgPool) -> Result<Snapshot, String> {
    load_as(pool, &master_key()).await
}

/// `load` with the given master key. A malformed one is its error, before reading the table.
pub async fn load_as(pool: &PgPool, master: &MasterKey) -> Result<Snapshot, String> {
    let (table, version) = load_table_with(pool, master.clone()?).await?;
    Ok(compose(container_vars(), table, version))
}

/// Sets a variable in the table and notifies the replicas (the notice goes out on commit). With the
/// key of the environment: only for what runs without an engine (the CLI); an engine uses [`set_as`].
pub async fn set(pool: &PgPool, name: &str, value: &str) -> Result<(), String> {
    set_as(pool, &master_key(), name, value).await
}

/// `set` with the given master key. Malformed or missing, it is an error before anything else.
pub async fn set_as(
    pool: &PgPool,
    master: &MasterKey,
    name: &str,
    value: &str,
) -> Result<(), String> {
    let key = master
        .clone()?
        .ok_or_else(|| format!("missing {KEY_VAR} (generate one with `vitral env keygen`)"))?;
    set_with(pool, &key, name, value).await
}

/// `set` with the given key.
pub async fn set_with(pool: &PgPool, key: &[u8; 32], name: &str, value: &str) -> Result<(), String> {
    validate_name(name)?;
    validate_value(name, value)?;
    let (nonce, ct) = encrypt(key, name, value)?;
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    // One change at a time: the total cap is measured with the table at rest.
    sqlx::query("INSERT INTO env_version (id, v) VALUES (true, 0) ON CONFLICT (id) DO NOTHING")
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query("SELECT v FROM env_version WHERE id FOR UPDATE")
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    // With a different key, the new row could not be read along with the others and the next startup
    // would fail: before writing, the key has to open an existing row.
    let existing: Option<(String, Vec<u8>, Vec<u8>)> =
        sqlx::query_as("SELECT name, nonce, value FROM env_vars WHERE name <> $1 LIMIT 1")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    if let Some((other, nonce, ct)) = existing {
        decrypt(key, &other, &nonce, &ct)?;
    }
    // Size (approximated by the ciphertext: same length as the value) and count, without decrypting.
    let rows: Vec<(String, i32)> = sqlx::query_as("SELECT name, length(value) - 16 FROM env_vars")
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    let mut sizes: BTreeMap<String, usize> = container_vars()
        .into_iter()
        .map(|(k, v)| {
            let n = k.len() + v.len();
            (k, n)
        })
        .collect();
    for (k, len) in rows {
        sizes.insert(k.clone(), k.len() + len.max(0) as usize);
    }
    sizes.insert(name.to_string(), name.len() + value.len());
    if sizes.len() > MAX_VARS {
        return Err(format!("more than {MAX_VARS} variables"));
    }
    if sizes.values().sum::<usize>() > MAX_TOTAL_BYTES {
        return Err(format!("variables exceed {MAX_TOTAL_BYTES} bytes in total"));
    }
    sqlx::query(
        "INSERT INTO env_vars (name, nonce, value, updated_at) VALUES ($1, $2, $3, now()) \
         ON CONFLICT (name) DO UPDATE SET nonce = excluded.nonce, value = excluded.value, updated_at = now()",
    )
    .bind(name)
    .bind(&nonce)
    .bind(&ct)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    bump(&mut tx).await?;
    tx.commit().await.map_err(|err| err.to_string())
}

/// Removes a variable from the table. `false` if it was not there (a container variable is not removed here).
pub async fn unset(pool: &PgPool, name: &str) -> Result<bool, String> {
    validate_name(name)?;
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    let gone = sqlx::query("DELETE FROM env_vars WHERE name = $1")
        .bind(name)
        .execute(&mut *tx)
        .await
        .map_err(|err| err.to_string())?
        .rows_affected()
        > 0;
    if gone {
        bump(&mut tx).await?;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(gone)
}

async fn bump(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<(), String> {
    let v: i64 = sqlx::query_scalar(
        "INSERT INTO env_version (id, v) VALUES (true, 1) ON CONFLICT (id) DO UPDATE SET v = env_version.v + 1 RETURNING v",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(CHANNEL)
        .bind(v.to_string())
        .execute(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// What `vitral env list` and `GET /admin/env` show: name, source and date, never the value.
#[derive(Debug, serde::Serialize)]
pub struct Entry {
    pub name: String,
    pub source: &'static str,
    #[serde(rename = "updatedAt")]
    pub updated_at: Option<String>,
}

pub async fn list(pool: &PgPool) -> Result<Vec<Entry>, String> {
    let rows: Vec<(String, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT name, updated_at FROM env_vars ORDER BY name")
            .fetch_all(pool)
            .await
            .map_err(|err| err.to_string())?;
    let container = container_vars();
    let mut out: BTreeMap<String, Entry> = container
        .keys()
        .map(|k| (k.clone(), Entry { name: k.clone(), source: Source::Container.as_str(), updated_at: None }))
        .collect();
    for (name, at) in rows {
        let source = if container.contains_key(&name) { Source::TableOverContainer } else { Source::Table };
        out.insert(name.clone(), Entry { name, source: source.as_str(), updated_at: Some(at.to_rfc3339()) });
    }
    Ok(out.into_values().collect())
}

/// The value the scene sees (table or container), for `vitral env get`.
pub async fn get(pool: &PgPool, name: &str) -> Result<Option<(String, Source)>, String> {
    validate_name(name)?;
    let snap = load(pool).await?;
    Ok(snap.vars.get(name).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypts_and_decrypts_with_name_as_associated_data() {
        let key = parse_key(&new_key_hex()).unwrap();
        let (nonce, ct) = encrypt(&key, "API", "secret-123").unwrap();
        assert!(!ct.windows(6).any(|w| w == b"secret"));
        assert_eq!(decrypt(&key, "API", &nonce, &ct).unwrap(), "secret-123");
        assert!(decrypt(&key, "OTHER", &nonce, &ct).is_err(), "another row does not decrypt");
        let other = parse_key(&new_key_hex()).unwrap();
        assert!(decrypt(&other, "API", &nonce, &ct).is_err());
    }

    #[test]
    fn table_wins_and_is_masked_in_logs() {
        let c = BTreeMap::from([("A".to_string(), "container".to_string()), ("B".to_string(), "b-val".to_string())]);
        let t = BTreeMap::from([("A".to_string(), "table-1234".to_string()), ("C".to_string(), "ok".to_string())]);
        let s = compose(c, t, 3);
        assert_eq!(s.vars["A"], ("table-1234".to_string(), Source::TableOverContainer));
        assert_eq!(s.vars["B"].1, Source::Container);
        assert_eq!(s.vars["C"].1, Source::Table);
        assert_eq!(s.redact("k=table-1234 b=b-val c=ok"), "k=[redacted] b=[redacted] c=ok");
        let parsed: serde_json::Value = serde_json::from_str(&serde_json::from_str::<String>(&s.js_literal).unwrap()).unwrap();
        assert_eq!(parsed["A"], "table-1234");
    }

    #[test]
    fn name_and_size_limits() {
        for ok in ["A", "ACME_API_KEY", "a1_b"] {
            validate_name(ok).unwrap();
        }
        for bad in ["", "1A", "_A", "A-B", "__proto__", "A B"] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
        assert!(validate_value("A", &"x".repeat(MAX_VALUE_BYTES + 1)).is_err());
        assert!(parse_key("short").is_err());
    }
}
