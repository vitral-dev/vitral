//! Idempotency key of a client mutation (`mutation_keys`).
//! This is not `effects`: that table is for action steps and its retention follows the job.
//! Here the scope is tenant + principal, and a retry returns the real commit.

use sha2::{Digest, Sha256};
use sqlx::PgPool;
use sqlx::Row;

use crate::isolate::CallFail;
use crate::sequence::Kick;

pub const INVALID: &str = "invalid idempotencyKey";
pub const MISMATCH: &str = "idempotencyKey already used with a different call";

/// Scope of a key: the call's tenant, the principal and the call itself.
pub struct KeyScope {
    pub tenant: String,
    pub principal: String,
    pub key: String,
    /// Mutation name. In the table the column is `fn`.
    pub func: String,
    pub args_hash: String,
    /// The old-style hash (`args.to_string()` as received), only when it differs from `args_hash`.
    /// A key stored by the previous binary within the TTL still works for its retry.
    /// Can be removed once no old-style rows remain (one TTL after the deploy).
    pub legacy_hash: Option<String>,
}

pub struct Stored {
    pub result: serde_json::Value,
    pub commit_num: Option<i64>,
    pub commit_id: Option<i64>,
}

fn ttl_hours() -> i32 {
    i32::try_from(crate::limits::mutation_key_ttl_hours()).unwrap_or(24)
}

/// `None` or JSON `null` means "no key". Any other type, or a string outside the rules, is invalid.
pub fn parse_key(value: Option<&serde_json::Value>) -> Result<Option<String>, &'static str> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => validate_key(text).map(Some),
        Some(_) => Err(INVALID),
    }
}

/// 1–128 of `[A-Za-z0-9_.:-]`. Length is in bytes: nothing outside that alphabet is accepted.
pub fn validate_key(text: &str) -> Result<String, &'static str> {
    let ok = (1..=128).contains(&text.len())
        && text
            .bytes()
            .all(|byte| matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b':' | b'-'));
    if ok { Ok(text.to_string()) } else { Err(INVALID) }
}

/// Hex SHA-256 of the canonical form of the args (object keys sorted, at every
/// depth). `serde_json` is compiled with `preserve_order` (deno requires it), so
/// `args.to_string()` keeps the order they arrived in: two clients that serialize the
/// same keys in a different order would produce different hashes.
pub fn args_hash(args: &serde_json::Value) -> String {
    hex_sha256(crate::subscribe::canonical(args).as_bytes())
}

/// The hash the previous binary stored, if it differs from the canonical one.
pub fn legacy_args_hash(args: &serde_json::Value) -> Option<String> {
    let legacy = hex_sha256(args.to_string().as_bytes());
    (legacy != args_hash(args)).then_some(legacy)
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Live row (`at` within the TTL) with the same function and the same args. A different call
/// with the same key is a caller error. An expired row does not show up: it can be overwritten.
pub async fn lookup(pool: &PgPool, scope: &KeyScope) -> Result<Option<Stored>, CallFail> {
    let row = sqlx::query(
        "SELECT fn, args_hash, result, commit_num, commit_id FROM mutation_keys \
         WHERE tenant = $1 AND principal = $2 AND key = $3 \
           AND at > now() - make_interval(hours => $4)",
    )
    .bind(&scope.tenant)
    .bind(&scope.principal)
    .bind(&scope.key)
    .bind(ttl_hours())
    .fetch_optional(pool)
    .await
    .map_err(|err| CallFail::internal(err.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let func: String = row.try_get("fn").map_err(|err| CallFail::internal(err.to_string()))?;
    let hash: String = row
        .try_get("args_hash")
        .map_err(|err| CallFail::internal(err.to_string()))?;
    let same_args = hash == scope.args_hash || scope.legacy_hash.as_deref() == Some(hash.as_str());
    if func != scope.func || !same_args {
        return Err(CallFail::caller(MISMATCH));
    }
    let result: serde_json::Value = row
        .try_get("result")
        .map_err(|err| CallFail::internal(err.to_string()))?;
    let commit_num: Option<i64> = row
        .try_get("commit_num")
        .map_err(|err| CallFail::internal(err.to_string()))?;
    let commit_id: Option<i64> = row
        .try_get("commit_id")
        .map_err(|err| CallFail::internal(err.to_string()))?;
    Ok(Some(Stored {
        result,
        commit_num,
        commit_id,
    }))
}

/// Inserts the key. If an expired row is already there (the sweep has not run yet), it replaces it.
/// If the row is still live, it touches nothing and `rows_affected` is 0: the caller rolls back and rereads.
pub fn insert_sql() -> &'static str {
    "INSERT INTO mutation_keys (tenant, principal, key, fn, args_hash, result, commit_num, at) \
     VALUES ($1, $2, $3, $4, $5, $6, $7, now()) \
     ON CONFLICT (tenant, principal, key) DO UPDATE \
     SET fn = EXCLUDED.fn, args_hash = EXCLUDED.args_hash, result = EXCLUDED.result, \
         commit_num = EXCLUDED.commit_num, commit_id = NULL, at = now() \
     WHERE mutation_keys.at < now() - make_interval(hours => $8)"
}

/// The number the client sees. If `commit_num` is set, it is that. If only the `id` is left and the
/// `commits` row still exists, `settle` numbers it (also if it has no number yet). If the
/// row was pruned, any commit ≥ the real one works for the client: the current maximum is used.
/// `settle` is never called with a deleted id: it would wait until it gave up.
pub async fn resolve_commit(
    pool: &PgPool,
    kick: &Kick,
    commit_num: Option<i64>,
    commit_id: Option<i64>,
) -> Result<i64, String> {
    if let Some(num) = commit_num {
        return Ok(num);
    }
    if let Some(id) = commit_id {
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM commits WHERE id = $1")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(|err| err.to_string())?;
        if exists.is_some() {
            return kick.settle(pool, id).await;
        }
    }
    sqlx::query_scalar("SELECT coalesce(max(num), 0)::bigint FROM commits")
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

/// Deletes expired keys, 1000 at a time, until a batch comes back short.
/// Yields the thread between batches. One pass never exceeds `PASS_BUDGET`:
/// above ~14 keys/s the old cap (50 batches) was not enough and the
/// table grew without bound. If the time budget cuts the pass short, the next hour continues.
/// Logs how many rows it deleted.
pub async fn expire(pool: &PgPool) -> Result<u64, String> {
    const BATCH: i64 = 1000;
    const PASS_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
    let started = std::time::Instant::now();
    let mut total = 0u64;
    let mut capped = false;
    loop {
        if started.elapsed() >= PASS_BUDGET {
            capped = true;
            break;
        }
        let done = sqlx::query(
            "DELETE FROM mutation_keys WHERE ctid IN ( \
               SELECT ctid FROM mutation_keys \
               WHERE at < now() - make_interval(hours => $1) \
               LIMIT $2)",
        )
        .bind(ttl_hours())
        .bind(BATCH)
        .execute(pool)
        .await
        .map_err(|err| err.to_string())?
        .rows_affected();
        total += done;
        if done < BATCH as u64 {
            break;
        }
        tokio::task::yield_now().await;
    }
    if capped {
        eprintln!("mutation key sweep: {total} rows (pass time budget reached; the rest continues next pass)");
    } else if total > 0 {
        eprintln!("mutation key sweep: {total} rows");
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_does_not_depend_on_key_order() {
        let a: serde_json::Value =
            serde_json::from_str(r#"{"tenantId":"A","title":"one","meta":{"x":1,"y":[{"b":2,"a":1}]}}"#)
                .unwrap();
        let b: serde_json::Value =
            serde_json::from_str(r#"{"meta":{"y":[{"a":1,"b":2}],"x":1},"title":"one","tenantId":"A"}"#)
                .unwrap();
        // With `preserve_order` the text does change; the hash does not.
        assert_ne!(a.to_string(), b.to_string());
        assert_eq!(args_hash(&a), args_hash(&b));
    }

    #[test]
    fn different_values_give_different_hash() {
        let a: serde_json::Value = serde_json::from_str(r#"{"tenantId":"A","title":"one"}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"tenantId":"A","title":"two"}"#).unwrap();
        let c: serde_json::Value = serde_json::from_str(r#"{"tenantId":"A","title":["one"]}"#).unwrap();
        assert_ne!(args_hash(&a), args_hash(&b));
        assert_ne!(args_hash(&a), args_hash(&c));
    }

    #[test]
    fn legacy_hash_only_appears_when_different() {
        let sorted: serde_json::Value = serde_json::from_str(r#"{"a":1,"b":2}"#).unwrap();
        let unsorted: serde_json::Value = serde_json::from_str(r#"{"b":2,"a":1}"#).unwrap();
        assert_eq!(legacy_args_hash(&sorted), None);
        let legacy = legacy_args_hash(&unsorted).unwrap();
        assert_eq!(legacy, hex_sha256(br#"{"b":2,"a":1}"#));
        assert_ne!(legacy, args_hash(&unsorted));
    }
}
