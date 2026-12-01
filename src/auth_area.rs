//! Reserved names of the `_auth` area.
//!
//! The physical tables live in `schema.sql` (`auth_*`) and the engine creates them like the rest
//! of its tables. They are not documents. A scene does not declare or read them: a document
//! table name is reserved if it starts with `_auth` (case-sensitive),
//! if it is exactly one of [`TABLES`], or if it is a future physical name in [`FUTURE_TABLES`].
//! Native auth writes `auth_issuer` and `auth_signing_keys` (and `auth_audit` on rotation).
//! Sessions write sessions and refresh. Rate limits write `auth_rate_limits` and add `auth_audit` rows.
//! Passwords write verified emails, challenges, and, if someone disables
//! a user, `auth_users`. OAuth writes `auth_accounts` and `auth_oauth_requests`.
//! Magic link and email OTP reuse `auth_challenges`. TOTP writes `auth_totp`,
//! `auth_backup_codes`, and `auth_mfa_challenges`. Passkeys write `auth_passkeys` and
//! `auth_passkey_challenges`.
//! `vitral export` fails if `documents` already has rows with one of these names
//! (it does not omit them). See `docs/operations/auth-area.md`.

/// Prefix the scene sees. `_Auth` does not match.
pub const RESERVED_PREFIX: &str = "_auth";

/// Physical names in `schema.sql`. The `auth_` prefix is not reserved: `auth` and
/// `author` are still document tables.
pub const TABLES: &[&str] = &[
    "auth_sessions",
    "auth_refresh_tokens",
    "auth_passwords",
    "auth_verified_emails",
    "auth_challenges",
    "auth_signing_keys",
    "auth_rate_limits",
    "auth_audit",
    "auth_issuer",
    "auth_users",
    "auth_accounts",
    "auth_oauth_requests",
    "auth_totp",
    "auth_backup_codes",
    "auth_mfa_challenges",
    "auth_passkeys",
    "auth_passkey_challenges",
];

/// Future physical names. They are reserved now so documents do not break once they exist.
/// Passkeys moved `auth_passkeys` to [`TABLES`]. The array stays for the next name.
pub const FUTURE_TABLES: &[&str] = &[];

/// Prefix of the `vitral export` error when there are document rows with a reserved name.
pub const EXPORT_BLOCKED_PREFIX: &str =
    "export: there are rows in document tables with a reserved name";

pub fn exact_reserved_names() -> impl Iterator<Item = &'static str> {
    TABLES.iter().copied().chain(FUTURE_TABLES.iter().copied())
}

pub fn is_reserved_document_table(name: &str) -> bool {
    name.starts_with(RESERVED_PREFIX) || TABLES.contains(&name) || FUTURE_TABLES.contains(&name)
}

pub fn reserved_message(name: &str) -> String {
    format!("{name}: reserved name of the _auth area")
}

pub fn export_blocked_message(tables: &[String]) -> String {
    format!(
        "{EXPORT_BLOCKED_PREFIX} in the _auth area ({}). The zip was not written. \
         Way out: export with the previous binary, rename each tables/<name>.jsonl entry \
         to a name that is not reserved, and import. A zip that still has one of those \
         entries is rejected as a whole, even with --table for another table. If this binary is \
         already running, stop the engine first, rename table_name in documents to a name that \
         does not exist, and export again.",
        tables.join(", ")
    )
}

pub fn is_export_blocked(err: &str) -> bool {
    err.starts_with(EXPORT_BLOCKED_PREFIX)
}

/// Loose index scan of the distinct names in `documents`.
///
/// Each step is `min(table_name)` with `table_name >` the previous one, so Postgres
/// uses `documents_pkey (table_name, id)`: one probe per name, not one read
/// per row. The reserved filter is not in the SQL: it is applied by
/// [`is_reserved_document_table`].
pub const STRANDED_TABLE_SCAN_SQL: &str = "\
WITH RECURSIVE t(n) AS ( \
    SELECT min(table_name) FROM documents \
    UNION ALL \
    SELECT (SELECT min(table_name) FROM documents WHERE table_name > t.n) \
    FROM t WHERE t.n IS NOT NULL \
) SELECT n FROM t WHERE n IS NOT NULL";

/// Time limit of the startup scan. Seconds, with an `s` suffix (`SET LOCAL statement_timeout`).
pub const STRANDED_SCAN_TIMEOUT: &str = "3s";

/// Tables in `documents` whose name is reserved. Empty if there are no rows.
///
/// Runs in a transaction with [`STRANDED_SCAN_TIMEOUT`]. If the limit expires or
/// the query fails, the error is returned: startup logs `could not check` and continues.
pub async fn stranded_document_tables(pool: &sqlx::PgPool) -> Result<Vec<String>, String> {
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    if let Err(err) = sqlx::query(&format!("SET LOCAL statement_timeout = '{STRANDED_SCAN_TIMEOUT}'"))
        .execute(&mut *tx)
        .await
    {
        let _ = tx.rollback().await;
        return Err(err.to_string());
    }
    let fetched = sqlx::query_scalar::<_, String>(STRANDED_TABLE_SCAN_SQL)
        .fetch_all(&mut *tx)
        .await;
    let names = match fetched {
        Ok(names) => names,
        Err(err) => {
            let _ = tx.rollback().await;
            return Err(err.to_string());
        }
    };
    if let Err(err) = tx.commit().await {
        return Err(err.to_string());
    }
    let mut reserved: Vec<String> = names
        .into_iter()
        .filter(|name| is_reserved_document_table(name))
        .collect();
    reserved.sort();
    Ok(reserved)
}

/// Warning at startup. It does not block startup: the export is what fails.
///
/// A scan error (including the `statement_timeout`) is returned as is. The caller
/// at startup logs it as `could not check` and continues.
pub async fn warn_stranded_documents(pool: &sqlx::PgPool) -> Result<(), String> {
    let names = stranded_document_tables(pool).await?;
    if names.is_empty() {
        return Ok(());
    }
    eprintln!(
        "vitral: WARNING: documents has rows in reserved tables of the _auth area ({}). \
         Scenes and the data browser do not read them, and vitral export fails while they remain. \
         Way out: export with the previous binary, rename each tables/<name>.jsonl to a name \
         that is not reserved, and import. If this binary is already running, stop the engine \
         first and rename table_name in documents to a name that does not exist.",
        names.join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_and_physical_names_are_reserved() {
        assert_eq!(TABLES.len(), 17);
        assert_eq!(FUTURE_TABLES.len(), 0);
        let exact: Vec<&str> = exact_reserved_names().collect();
        assert_eq!(exact.len(), TABLES.len() + FUTURE_TABLES.len());
        for name in &exact {
            assert!(is_reserved_document_table(name), "{name}");
            assert!(name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'), "{name}");
            assert!(!name.starts_with(RESERVED_PREFIX), "{name}");
            assert!(reserved_message(name).contains(name), "{name}");
        }
        for name in TABLES {
            assert!(!FUTURE_TABLES.contains(name), "{name}");
        }
        for name in ["_auth", "_auth_sessions", "_authSessions", "_authentication"] {
            assert!(is_reserved_document_table(name), "{name}");
        }
        for name in [
            "_Auth",
            "auth",
            "author",
            "auth_session",
            "auth_sessions_extra",
            "auth_account",
            "auth_issuers",
            "Auth_sessions",
            "notes",
            "members",
            "_documents",
        ] {
            assert!(!is_reserved_document_table(name), "{name}");
        }
        let blocked = export_blocked_message(&["auth_sessions".into(), "_auth".into()]);
        assert!(is_export_blocked(&blocked), "{blocked}");
        assert!(blocked.contains("auth_sessions") && blocked.contains("previous binary"), "{blocked}");
        assert!(blocked.contains("stop the engine") && blocked.contains("does not exist"), "{blocked}");
        assert!(!is_export_blocked("some other error"));
        let sql = STRANDED_TABLE_SCAN_SQL.to_ascii_lowercase();
        assert!(sql.contains("with recursive"), "{sql}");
        assert!(sql.contains("min(table_name)"), "{sql}");
        assert!(sql.contains("table_name > t.n"), "{sql}");
        assert!(!sql.contains("starts_with"), "{sql}");
        assert!(!sql.contains("distinct"), "{sql}");
        let secs: u64 = STRANDED_SCAN_TIMEOUT
            .strip_suffix('s')
            .and_then(|n| n.parse().ok())
            .expect(STRANDED_SCAN_TIMEOUT);
        assert!((1..=10).contains(&secs), "{STRANDED_SCAN_TIMEOUT}");
    }
}
