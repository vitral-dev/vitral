use std::env;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

#[tokio::main]
async fn main() -> Result<(), String> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("keys") => keys_cmd(args).await,
        Some("admin-keys") => admin_keys_cmd(args).await,
        Some("codegen") => codegen_cmd(args).await,
        Some("access") => access_cmd(args).await,
        Some("migrate") => migrate_cmd(args).await,
        Some("export") => export_cmd(args).await,
        Some("import") => import_cmd(args).await,
        Some("env") => env_cmd(args).await,
        Some("auth") => auth_cmd(args).await,
        Some("backup") => backup_cmd(args).await,
        Some("logs") => logs_cmd(args).await,
        Some("sql") => sql_cmd(args).await,
        Some("sql-door") => vitral::sqldoor::run_from_env().await,
        Some(cmd) => Err(format!("unknown command: {cmd}")),
        None => serve().await,
    }
}

async fn serve() -> Result<(), String> {
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let port: u16 = env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8787);
    let bind = env::var("VITRAL_BIND")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "127.0.0.1".into());
    vitral::admin::check_dev_admin_bind(&bind, env::var(vitral::admin::TOKEN_VAR).ok().as_deref())?;
    let scenes = env::var("SCENES_DIR").unwrap_or_else(|_| "./scenes".into());
    let file_root = PathBuf::from(env::var("FILE_ROOT").unwrap_or_else(|_| "./data/files".into()));
    // Warn only: a deployment that is already running still starts (see `access_lint`). In push mode
    // the scenes do not come from SCENES_DIR, so there is nothing there to lint.
    if matches!(vitral::deploy::ScenesSource::from_env(), Ok(vitral::deploy::ScenesSource::Dir)) {
        vitral::access_lint::warn_dir(Path::new(&scenes));
    }
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    let engine =
        vitral::subscribe::Engine::boot(pool, Path::new(&scenes), true, file_root).await?;
    let listener = vitral::server::serve(engine.clone(), &format!("{bind}:{port}")).await?;
    let shown = if bind == "0.0.0.0" || bind == "::" { "127.0.0.1" } else { bind.as_str() };
    eprintln!("vitral on ws://{shown}:{}/", listener.port);
    wait_for_signal().await;
    eprintln!("vitral: shutting down");
    engine.request_shutdown();
    // Let in-flight requests finish, with a cap.
    let grace = std::time::Duration::from_secs(
        env::var("VITRAL_SHUTDOWN_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(10),
    );
    if tokio::time::timeout(grace, listener.handle).await.is_err() {
        eprintln!("vitral: forced shutdown after {grace:?}");
    }
    // Flush remaining `console.*` lines to the database before exit.
    if !engine.flush_logs(std::time::Duration::from_secs(3)).await {
        eprintln!("vitral: not all function logs could be stored");
    }
    Ok(())
}

/// Ctrl-C or SIGTERM (what an orchestrator sends when it stops the container).
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                tokio::signal::ctrl_c().await.ok();
            }
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.ok();
}

/// `vitral codegen <out-dir>`: evaluates the scenes in SCENES_DIR and writes the types.
async fn codegen_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let out = PathBuf::from(args.next().ok_or("the output directory is required")?);
    if args.next().is_some() {
        return Err("too many arguments".into());
    }
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let scenes = env::var("SCENES_DIR").unwrap_or_else(|_| "./scenes".into());
    let file_root = std::env::temp_dir().join("vitral-codegen");
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    let engine = vitral::subscribe::Engine::boot(pool, Path::new(&scenes), false, file_root).await?;
    let registry = engine.registry_snapshot();
    engine.request_shutdown();
    std::fs::create_dir_all(&out).map_err(|err| err.to_string())?;
    std::fs::write(out.join("dataModel.d.ts"), vitral::codegen::data_model(&registry))
        .map_err(|err| err.to_string())?;
    std::fs::write(out.join("api.d.ts"), vitral::codegen::api(&registry)).map_err(|err| err.to_string())?;
    eprintln!("types written to {}", out.display());
    Ok(())
}

/// `vitral access check [DIR] [--strict]`: what `access` each public function in the scenes of DIR
/// declares (by default SCENES_DIR, then ./scenes) and what is missing, without starting the server.
/// Exits with 0 unless `--strict` is set and there is a function without `access` or a public `action`.
async fn access_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    const USAGE: &str = "usage: vitral access check [DIR] [--strict]";
    if args.next().as_deref() != Some("check") {
        return Err(USAGE.into());
    }
    let (mut dir, mut strict) = (None, false);
    for arg in args {
        match arg.as_str() {
            "--strict" => strict = true,
            flag if flag.starts_with("--") => return Err(format!("unknown option: {flag}\n{USAGE}")),
            _ if dir.is_none() => dir = Some(PathBuf::from(arg)),
            _ => return Err(format!("too many arguments\n{USAGE}")),
        }
    }
    let dir = dir.unwrap_or_else(|| PathBuf::from(env::var("SCENES_DIR").unwrap_or_else(|_| "./scenes".into())));
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    let report = vitral::access::check_dir(&pool, &dir).await?;
    print!("{}", report.render(env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true")));
    if strict && report.has_problems() {
        return Err(format!(
            "access check --strict: {} function(s) without access",
            report.missing.len()
        ));
    }
    Ok(())
}

/// Engine without a worker for one-off commands (it runs no jobs or crons).
async fn cli_engine() -> Result<std::sync::Arc<vitral::subscribe::Engine>, String> {
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let scenes = env::var("SCENES_DIR").unwrap_or_else(|_| "./scenes".into());
    let file_root = PathBuf::from(env::var("FILE_ROOT").unwrap_or_else(|_| "./data/files".into()));
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    vitral::subscribe::Engine::boot(pool, Path::new(&scenes), false, file_root).await
}

type Flags = Vec<(String, Option<String>)>;

/// Splits `--flag value` / `--flag` from the positional arguments.
fn split_flags(args: impl Iterator<Item = String>, with_value: &[&str]) -> Result<(Vec<String>, Flags), String> {
    let mut pos = Vec::new();
    let mut flags = Vec::new();
    let mut args = args.peekable();
    while let Some(a) = args.next() {
        if let Some(name) = a.strip_prefix("--") {
            let value = if with_value.contains(&name) {
                Some(args.next().ok_or(format!("--{name} needs a value"))?)
            } else {
                None
            };
            flags.push((name.to_string(), value));
        } else {
            pos.push(a);
        }
    }
    Ok((pos, flags))
}

/// `vitral migrate run <name> [--dry-run]` | `vitral migrate status`
async fn migrate_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    match args.next().as_deref() {
        Some("run") => {
            let (pos, flags) = split_flags(args, &[])?;
            let [name] = pos.as_slice() else { return Err("usage: vitral migrate run <name> [--dry-run]".into()) };
            let mut dry = false;
            for (f, _) in &flags {
                match f.as_str() {
                    "dry-run" => dry = true,
                    other => return Err(format!("unknown option: --{other}")),
                }
            }
            let engine = cli_engine().await?;
            let out = vitral::migrations::run(&engine, name, dry, None).await;
            engine.request_shutdown();
            let p = out?;
            eprintln!(
                "{name}{}: {} processed, {} changed{}",
                if dry { " (dry-run)" } else { "" },
                p.processed,
                p.changed,
                if p.done { ", done" } else { "" }
            );
            Ok(())
        }
        Some("status") => {
            let engine = cli_engine().await?;
            let out = vitral::migrations::status(&engine).await;
            engine.request_shutdown();
            for (name, table, p) in out? {
                println!("{name}\t{table}\t{}\t{}\t{}", p.processed, p.changed, if p.done { "done" } else { "pending" });
            }
            Ok(())
        }
        _ => Err("usage: vitral migrate run <name> [--dry-run] | vitral migrate status".into()),
    }
}

/// `vitral export <file.zip> [--tenant t]`
async fn export_cmd(args: impl Iterator<Item = String>) -> Result<(), String> {
    let (pos, flags) = split_flags(args, &["tenant"])?;
    let [file] = pos.as_slice() else { return Err("usage: vitral export <file.zip> [--tenant t]".into()) };
    let mut tenant = None;
    for (f, v) in flags {
        match f.as_str() {
            "tenant" => tenant = v,
            other => return Err(format!("unknown option: --{other}")),
        }
    }
    let engine = cli_engine().await?;
    let out = vitral::transfer::export(&engine, Path::new(file), tenant.as_deref()).await;
    engine.request_shutdown();
    let s = out?;
    for (t, n) in &s.tables {
        eprintln!("{t}: {n}");
    }
    eprintln!("files: {} (manifest only)", s.files);
    Ok(())
}

/// `vitral import <file.zip> [--table t] [--replace|--append] [--tenant t]`
async fn import_cmd(args: impl Iterator<Item = String>) -> Result<(), String> {
    let (pos, flags) = split_flags(args, &["table", "tenant"])?;
    let [file] = pos.as_slice() else {
        return Err("usage: vitral import <file.zip> [--table t] [--replace|--append] [--tenant t]".into());
    };
    let (mut table, mut tenant, mut mode) = (None, None, vitral::transfer::ImportMode::Append);
    for (f, v) in flags {
        match f.as_str() {
            "table" => table = v,
            "tenant" => tenant = v,
            "replace" => mode = vitral::transfer::ImportMode::Replace,
            "append" => mode = vitral::transfer::ImportMode::Append,
            other => return Err(format!("unknown option: --{other}")),
        }
    }
    let engine = cli_engine().await?;
    let out = vitral::transfer::import(&engine, Path::new(file), table.as_deref(), mode, tenant.as_deref()).await;
    engine.request_shutdown();
    for (t, n) in out?.tables {
        eprintln!("{t}: {n}");
    }
    Ok(())
}

async fn keys_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    vitral::db::apply_schema(&pool).await?;
    match args.next().as_deref() {
        Some("create") => {
            let name = args.next().ok_or("name is required")?;
            // `keys create NAME [--tenant T]`: the key only passes requireMember in that tenant.
            let tenant = match args.next().as_deref() {
                None => None,
                Some("--tenant") => Some(args.next().ok_or("tenant is required")?),
                Some(_) => return Err("too many arguments".into()),
            };
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let issued = vitral::apikeys::create_scoped(&pool, &name, tenant.as_deref()).await?;
            eprintln!(
                "key {} ({}). Copy it now: it will not be shown again.",
                issued.name, issued.prefix
            );
            println!("{}", issued.plaintext);
            Ok(())
        }
        Some("list") => {
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let rows = vitral::apikeys::list(&pool).await?;
            println!("id\tname\tprefix\ttenant\tcreated\trevoked");
            for row in rows {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    row.id,
                    row.name,
                    row.prefix,
                    row.tenant_id.as_deref().unwrap_or("*"),
                    stamp(row.created_at),
                    row.revoked_at.map(stamp).unwrap_or_else(|| "-".into()),
                );
            }
            Ok(())
        }
        Some("revoke") => {
            let name_or_id = args.next().ok_or("name or id is required")?;
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let row = vitral::apikeys::revoke(&pool, &name_or_id).await?;
            println!("revoked\t{}\t{}", row.id, row.name);
            Ok(())
        }
        Some(other) => Err(format!("unknown command: keys {other}")),
        None => Err("a keys subcommand (create, list, revoke) is required".into()),
    }
}

/// `vitral admin-keys create NAME --scope data:read|data:write|auth:admin` | `list` | `revoke NAME-or-ID`.
/// `vak_` keys for the data browser. The secret is printed once. The list does not include the hash.
async fn admin_keys_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    const USAGE: &str = "usage: vitral admin-keys create <name> --scope data:read|data:write|auth:admin";
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    vitral::db::apply_schema(&pool).await?;
    match args.next().as_deref() {
        Some("create") => {
            let (pos, flags) = split_flags(args, &["scope"])?;
            let [name] = pos.as_slice() else {
                return Err(USAGE.into());
            };
            let mut scope = None;
            for (flag, value) in flags {
                match flag.as_str() {
                    "scope" => {
                        if scope.is_some() {
                            return Err("repeated scope".into());
                        }
                        scope = value;
                    }
                    other => return Err(format!("unknown option: --{other}")),
                }
            }
            let scope = scope.ok_or("missing --scope")?;
            let issued = vitral::adminkeys::create(&pool, name, &scope).await?;
            eprintln!(
                "key {} ({}, {}). Copy it now: it will not be shown again.",
                issued.name,
                issued.prefix,
                issued.scopes.join(",")
            );
            println!("{}", issued.plaintext);
            Ok(())
        }
        Some("list") => {
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let rows = vitral::adminkeys::list(&pool).await?;
            println!("id\tname\tprefix\tscopes\tcreated\trevoked");
            for row in rows {
                let scopes = if row.scopes.is_empty() {
                    "-".into()
                } else {
                    row.scopes.join(",")
                };
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    row.id,
                    row.name,
                    row.prefix,
                    scopes,
                    stamp(row.created_at),
                    row.revoked_at.map(stamp).unwrap_or_else(|| "-".into()),
                );
            }
            Ok(())
        }
        Some("revoke") => {
            let name_or_id = args.next().ok_or("name or id is required")?;
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let row = vitral::adminkeys::revoke(&pool, &name_or_id).await?;
            println!("revoked\t{}\t{}", row.id, row.name);
            Ok(())
        }
        Some(other) => Err(format!("unknown command: admin-keys {other}")),
        None => Err("an admin-keys subcommand (create, list, revoke) is required".into()),
    }
}

/// `vitral sql harden [--print|--check]` |
/// `vitral sql readers create <name> [--tenant T]... [--ip CIDR]... [--connections N]` |
/// `readers allow <name> [--ip CIDR]...` | `readers list` | `readers revoke <name>`.
/// Read-only SQL access (see `docs/operations/sql-read.md`).
async fn sql_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    const USAGE: &str = "usage: vitral sql harden [--print|--check] | readers create <name> [--tenant T]... [--ip CIDR]... [--connections N] | readers allow <name> [--ip CIDR]... | readers list | readers revoke <name>";
    match args.next().as_deref() {
        Some("harden") => return sql_harden(args).await,
        Some("readers") => {}
        _ => return Err(USAGE.into()),
    }
    match args.next().as_deref() {
        Some("create") => {
            let (pos, flags) = split_flags(args, &["tenant", "ip", "connections"])?;
            let [name] = pos.as_slice() else { return Err(USAGE.into()) };
            let mut tenants = Vec::new();
            let mut ips = Vec::new();
            let mut connections = vitral::sqlread::DEFAULT_CONNECTIONS;
            for (flag, value) in flags {
                match (flag.as_str(), value) {
                    ("tenant", Some(t)) => tenants.push(t),
                    ("ip", Some(ip)) => ips.push(ip),
                    ("connections", Some(n)) => {
                        connections = n.parse().map_err(|_| "--connections needs a number".to_string())?
                    }
                    _ => return Err(format!("unknown option: --{flag}")),
                }
            }
            let tenants = if tenants.is_empty() { None } else { Some(tenants) };
            let engine = cli_engine().await?;
            let registry = engine.registry_snapshot();
            let out = vitral::sqlread::create_reader(engine.pool(), &registry, name, tenants, &ips, connections).await;
            engine.request_shutdown();
            let issued = out.map_err(|err| err.to_string())?;
            for note in &issued.skipped {
                eprintln!("view skipped: {note}");
            }
            let opts = engine.pool().connect_options();
            eprintln!(
                "reader {} ({}). Copy the password now: it will not be shown again.",
                issued.role,
                match &issued.tenants {
                    Some(list) => format!("tenants: {}", list.join(", ")),
                    None => "all tenants".into(),
                }
            );
            eprintln!(
                "host {}  port {}  database {}  user {}  schema {}  connections {}",
                opts.get_host(),
                opts.get_port(),
                issued.database,
                issued.role,
                issued.schema,
                issued.connections
            );
            eprintln!(
                "SQL door: {}",
                if issued.allowed_ips.is_empty() {
                    "closed for this reader (no --ip)".to_string()
                } else {
                    format!("open from {}", issued.allowed_ips.join(", "))
                }
            );
            eprintln!("password:");
            println!("{}", issued.password);
            Ok(())
        }
        Some("list") => {
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let (pool, _opts) = vitral::db::pool_for(&env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?, "public").await?;
            vitral::db::apply_schema(&pool).await?;
            println!("role\ttenants\tallowed_ips\tcreated\trole_exists\tlogin");
            for row in vitral::sqlread::list_readers(&pool).await.map_err(|err| err.to_string())? {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    row.role,
                    row.tenants.map(|t| t.join(",")).unwrap_or_else(|| "*".into()),
                    if row.allowed_ips.is_empty() { "-".into() } else { row.allowed_ips.join(",") },
                    stamp(row.created_at),
                    if row.exists { "yes" } else { "no" },
                    if row.login { "yes" } else { "no" },
                );
            }
            Ok(())
        }
        Some("revoke") => {
            let name = args.next().ok_or(USAGE)?;
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let (pool, _opts) = vitral::db::pool_for(&env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?, "public").await?;
            vitral::db::apply_schema(&pool).await?;
            let role = vitral::sqlread::revoke_reader(&pool, &name).await.map_err(|err| err.to_string())?;
            eprintln!("reader {role} revoked");
            Ok(())
        }
        Some("allow") => {
            let (pos, flags) = split_flags(args, &["ip"])?;
            let [name] = pos.as_slice() else { return Err(USAGE.into()) };
            let mut ips = Vec::new();
            for (flag, value) in flags {
                match (flag.as_str(), value) {
                    ("ip", Some(ip)) => ips.push(ip),
                    _ => return Err(format!("unknown option: --{flag}")),
                }
            }
            let (pool, _opts) = vitral::db::pool_for(&env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?, "public").await?;
            vitral::db::apply_schema(&pool).await?;
            let row = vitral::sqlread::set_reader_ips(&pool, name, &ips).await.map_err(|err| err.to_string())?;
            if row.allowed_ips.is_empty() {
                eprintln!("reader {}: SQL door closed", row.role);
            } else {
                eprintln!("reader {}: SQL door open from {}", row.role, row.allowed_ips.join(", "));
            }
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

/// `vitral sql harden --print` does not open the database. `--check` only reads. With no flag it runs `ensure`.
async fn sql_harden(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    match args.next().as_deref() {
        Some("--print") => {
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            print!("{}", vitral::sqlharden::script());
            Ok(())
        }
        Some("--check") => {
            if args.next().is_some() {
                return Err("too many arguments".into());
            }
            let pool = harden_pool().await?;
            let state = vitral::sqlharden::check(&pool).await?;
            finish_harden(pool, &state).await
        }
        None => {
            let pool = harden_pool().await?;
            let state = vitral::sqlharden::ensure(&pool).await?;
            finish_harden(pool, &state).await
        }
        Some(other) => Err(format!("unknown option: {other}")),
    }
}

async fn harden_pool() -> Result<sqlx::PgPool, String> {
    let url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&url, "public").await?;
    vitral::db::apply_schema(&pool).await?;
    Ok(pool)
}

async fn finish_harden(pool: sqlx::PgPool, state: &vitral::sqlharden::Hardening) -> Result<(), String> {
    if state.ok() {
        println!("ok");
        return Ok(());
    }
    println!("pending");
    for item in &state.missing {
        println!("{item}");
    }
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&pool)
        .await
        .map_err(|err| err.to_string())?;
    eprintln!("{}", vitral::sqlharden::superuser_hint(&database));
    pool.close().await;
    std::process::exit(3);
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339()
}

/// `vitral auth rotate-key [--emergency]`. Needs `DATABASE_URL` and `VITRAL_MASTER_KEY`. Prints the
/// new `kid`. Does not start the engine. Without the flag the previous key keeps verifying during the
/// overlap and sessions stay. `--emergency` is for a compromised key: no overlap, every session revoked.
/// `vitral auth import <file.jsonl> [--dry-run]`: see `auth_import_cmd`.
async fn auth_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    const USAGE: &str =
        "usage: vitral auth rotate-key [--emergency] | vitral auth import <file.jsonl> [--dry-run]";
    match args.next().as_deref() {
        Some("rotate-key") => {}
        Some("import") => return auth_import_cmd(args).await,
        _ => return Err(USAGE.into()),
    }
    let emergency = match (args.next().as_deref(), args.next()) {
        (None, _) => false,
        (Some("--emergency"), None) => true,
        (Some(other), None) if other.starts_with('-') => {
            return Err(format!("unknown option: {other}\n{USAGE}"));
        }
        _ => return Err(format!("too many arguments\n{USAGE}")),
    };
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    vitral::db::apply_schema(&pool).await?;
    if emergency {
        let done = vitral::auth::emergency_rotate_signing_key(&pool).await?;
        println!("{}", done.kid);
        eprintln!(
            "new key {}. The previous one ({}) and any other older key were deleted: their tokens are rejected now.",
            done.kid, done.previous_kid
        );
        eprintln!("{} sessions revoked. Every user has to sign in again.", done.revoked_sessions);
        if !done.announced {
            eprintln!(
                "WARNING: could not notify the running engines of the revocations. They reject the sessions already; \
                 open subscriptions close when an engine numbers the commits (about a second)."
            );
        }
        eprintln!("a service that verifies tokens with a cached JWKS accepts the old key until its cache expires: restart it.");
        return Ok(());
    }
    let kid = vitral::auth::rotate_signing_key(&pool).await?;
    println!("{kid}");
    eprintln!(
        "new key {kid}. The previous one stays in the JWKS during the overlap (access token + leeway + JWKS TTL)."
    );
    eprintln!("rotating does not revoke sessions. For a compromised key use --emergency.");
    Ok(())
}

/// `vitral auth import <file.jsonl> [--dry-run]`. Needs `DATABASE_URL`, and `VITRAL_MASTER_KEY`
/// only if a record carries `totp`. Does not start the engine. The JSON report goes to stdout and a
/// summary to stderr. Exits with 0 (clean), 3 (some `conflict` or `invalid`), 1 (error or abort)
/// or 4 (no `conflict` or `invalid`, the records committed and the run's audit row was not
/// written; the report is still printed). Precedence 1 > 3 > 4 > 0: a 1 or a 3 can also carry
/// `auditWritten: false`, and stderr still warns about it. See `docs/operations/auth-import.md`.
async fn auth_import_cmd(args: impl Iterator<Item = String>) -> Result<(), String> {
    const USAGE: &str = "usage: vitral auth import <file.jsonl> [--dry-run]";
    let (pos, flags) = split_flags(args, &[])?;
    let [file] = pos.as_slice() else {
        return Err(USAGE.into());
    };
    let mut dry_run = false;
    for (flag, _) in flags {
        match flag.as_str() {
            "dry-run" => dry_run = true,
            other => return Err(format!("unknown option: --{other}")),
        }
    }
    // The file is read before opening the database: a missing file touches nothing.
    let len = std::fs::metadata(file).map_err(|err| format!("{file}: {err}"))?.len();
    if len > vitral::auth_import::MAX_FILE_BYTES {
        return Err("the file exceeds 256 MiB".into());
    }
    let bytes = std::fs::read(file).map_err(|err| format!("{file}: {err}"))?;
    let master = vitral::envvars::master_key()?;
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    vitral::db::apply_schema(&pool).await?;
    let mode = vitral::auth_import::Mode { dry_run };
    let report = vitral::auth_import::run(&pool, master, &bytes, mode, &vitral::auth_import::Actor::cli())
        .await
        .map_err(|err| err.to_string())?;
    println!("{}", serde_json::to_string(&report).map_err(|err| err.to_string())?);
    eprintln!("{}", report.summary());
    let code = report.exit_code();
    if !report.audit_written {
        // Printed with any exit code: with 1 or 3 the code does not say it. No ids or emails.
        eprintln!(
            "WARNING: the run's audit row (`import` row in auth_audit) was not written; the records that \
             committed stay committed. The report carries \"auditWritten\": false (exit {code})."
        );
    }
    if code != 0 {
        pool.close().await;
        std::process::exit(code);
    }
    Ok(())
}

/// `vitral env list | get NAME | set NAME [VALUE] | unset NAME | keygen`. Without VALUE, `set`
/// reads it from stdin (so it stays out of the shell history). Applies without a restart: the engine
/// receives `NOTIFY vitral_env`.
async fn env_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let sub = args.next();
    if sub.as_deref() == Some("keygen") {
        println!("{}", vitral::envvars::new_key_hex());
        eprintln!("store it as VITRAL_MASTER_KEY (and in your secrets manager: without it neither the variables nor their backups can be read)");
        return Ok(());
    }
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    vitral::db::apply_schema(&pool).await?;
    let rest: Vec<String> = args.collect();
    match (sub.as_deref(), rest.as_slice()) {
        (Some("list"), []) => {
            println!("name\tsource\tupdated");
            for e in vitral::envvars::list(&pool).await? {
                println!("{}\t{}\t{}", e.name, e.source, e.updated_at.as_deref().unwrap_or("-"));
            }
            Ok(())
        }
        (Some("get"), [name]) => match vitral::envvars::get(&pool, name).await? {
            Some((value, _)) => {
                println!("{value}");
                Ok(())
            }
            None => Err(format!("{name} is not defined")),
        },
        (Some("set"), [name, value]) => {
            vitral::envvars::set(&pool, name, value).await?;
            eprintln!("{name} saved");
            Ok(())
        }
        (Some("set"), [name]) => {
            // Taken as read, except for one trailing line ending (`\n` or `\r\n`) like the one `echo` adds.
            let mut raw = Vec::new();
            let limit = vitral::envvars::MAX_VALUE_BYTES as u64 + 2;
            std::io::Read::read_to_end(&mut std::io::Read::take(std::io::stdin(), limit + 1), &mut raw)
                .map_err(|e| e.to_string())?;
            if raw.len() as u64 > limit {
                return Err(format!("{name}: the value exceeds {} bytes", vitral::envvars::MAX_VALUE_BYTES));
            }
            let value = String::from_utf8(raw).map_err(|_| "the value is not UTF-8".to_string())?;
            let value = value.strip_suffix("\r\n").or_else(|| value.strip_suffix('\n')).unwrap_or(&value);
            vitral::envvars::set(&pool, name, value).await?;
            eprintln!("{name} saved");
            Ok(())
        }
        (Some("unset"), [name]) => {
            if vitral::envvars::unset(&pool, name).await? {
                eprintln!("{name} removed from the table");
                Ok(())
            } else {
                Err(format!("{name} is not in the table (a container VITRAL_ENV_{name} must be removed in the container)"))
            }
        }
        _ => Err("usage: vitral env list | get NAME | set NAME [VALUE] | unset NAME | keygen".into()),
    }
}

/// `vitral backup run | list | verify <name|path|latest> [--restore-into URL] |
/// restore <name|path|latest> [--from-s3] --yes`. See docs/operations/backups.md.
async fn backup_cmd(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    use vitral::backup;
    let sub = args.next();
    let (pos, flags) = split_flags(args, &["restore-into", "dir"])?;
    let mut cfg = backup::Config::from_env()?;
    let (mut yes, mut from_s3, mut into, mut no_s3) = (false, false, None, false);
    for (f, v) in flags {
        match f.as_str() {
            "yes" => yes = true,
            "from-s3" => from_s3 = true,
            "no-s3" => no_s3 = true,
            "restore-into" => into = v,
            "dir" => cfg.dir = PathBuf::from(v.unwrap_or_default()),
            other => return Err(format!("unknown option: --{other}")),
        }
    }
    if no_s3 {
        cfg.s3 = None;
    }
    // Each option only where it does something: `restore --restore-into URL` would restore into DATABASE_URL.
    if into.is_some() && sub.as_deref() != Some("verify") {
        return Err("--restore-into only goes with verify".into());
    }
    if from_s3 && sub.as_deref() != Some("restore") {
        return Err("--from-s3 only goes with restore".into());
    }
    if yes && sub.as_deref() != Some("restore") {
        return Err("--yes only goes with restore".into());
    }
    let database_url = || env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string());
    let file_root = PathBuf::from(env::var("FILE_ROOT").unwrap_or_else(|_| "./data/files".into()));
    match (sub.as_deref(), pos.as_slice()) {
        (Some("run"), []) => {
            let url = database_url()?;
            let (pool, _) = vitral::db::pool_for(&url, "public").await?;
            vitral::db::apply_schema(&pool).await?;
            let target = backup::Target::of(&pool, &url, &file_root).await?;
            let m = backup::run(&pool, &target, &cfg).await?;
            println!("{}", cfg.dir.join(&m.name).display());
            eprintln!(
                "backup {}: database {} B, {} files ({} missing), {} documents{}",
                m.name,
                m.db.bytes,
                m.files.count,
                m.files.missing,
                m.contents.documents.values().sum::<i64>(),
                if cfg.s3.is_some() { ", uploaded to S3" } else { "" }
            );
            Ok(())
        }
        (Some("list"), []) => {
            println!("name\tcreated\tdb_bytes\tfiles\tdocuments\twhere");
            let local = backup::list_local(&cfg)?;
            for m in &local {
                println!(
                    "{}\t{}\t{}\t{}\t{}\tlocal",
                    m.name, m.created_at, m.db.bytes, m.files.count, m.contents.documents.values().sum::<i64>()
                );
            }
            if let Some(s3) = &cfg.s3 {
                for name in backup::s3_names(s3).await? {
                    println!("{name}\t-\t-\t-\t-\ts3");
                }
            }
            Ok(())
        }
        (Some("verify"), [which]) => {
            let dir = backup::resolve(&cfg, which)?;
            let m = backup::verify(&dir, &cfg).await?;
            eprintln!("{}: sums, pg_restore --list and ZIP ok", m.name);
            if let Some(url) = into {
                // Test restore into another (empty) database, with files in a temporary directory.
                // A random directory of its own (never the manifest's name in the path).
                let scratch = std::env::temp_dir().join(format!("vitral-verify-{:016x}", rand::random::<u64>()));
                std::fs::create_dir(&scratch).map_err(|e| format!("{}: {e}", scratch.display()))?;
                let root = scratch.join("files");
                let target = backup::Target { url, schema: m.schema.clone(), file_root: root.clone() };
                let out = backup::restore(&dir, &target, &cfg, true).await;
                let _ = std::fs::remove_dir_all(&scratch);
                let r = out?;
                eprintln!(
                    "test restore ok: {} documents, {} files, digest {}",
                    r.contents.documents.values().sum::<i64>(),
                    r.files,
                    r.contents.documents_digest
                );
            }
            Ok(())
        }
        (Some("restore"), [which]) => {
            let dir = if from_s3 {
                let s3 = cfg.s3.as_ref().ok_or("--from-s3 without VITRAL_BACKUP_S3_BUCKET")?;
                let name = if which == "latest" {
                    backup::s3_names(s3).await?.into_iter().next().ok_or("no backups in S3")?
                } else {
                    which.clone()
                };
                backup::download(s3, &name, &cfg).await?
            } else {
                backup::resolve(&cfg, which)?
            };
            let m = backup::read_manifest(&dir)?;
            if !yes {
                return Err(format!(
                    "this replaces the DATABASE_URL database and the FILE_ROOT files with {} ({}). Stop the engine first and repeat with --yes",
                    m.name, m.created_at
                ));
            }
            let url = database_url()?;
            // The target is the engine's (`public`: the whole database), not whatever the manifest says.
            let (pool, _) = vitral::db::pool_for(&url, "public").await?;
            let target = backup::Target::of(&pool, &url, &file_root).await?;
            pool.close().await;
            let r = backup::restore(&dir, &target, &cfg, false).await?;
            eprintln!(
                "restored {}: {} documents, {} files; counts and digest match the manifest",
                r.manifest.name,
                r.contents.documents.values().sum::<i64>(),
                r.files
            );
            Ok(())
        }
        _ => Err("usage: vitral backup run | list | verify <name|path|latest> [--restore-into URL] | restore <name|path|latest> [--from-s3] --yes".into()),
    }
}

const LOGS_USAGE: &str = "usage: vitral logs [--function NAME] [--tenant ID] [--level debug|log|info|warn|error] [--since 30m|2h|7d|RFC3339] [--limit N] [--follow] [--json]";

/// `vitral logs`: the functions' `console.*` lines (`function_logs`), straight from the database
/// (`DATABASE_URL`). `--follow` keeps showing new ones (polls every half second).
async fn logs_cmd(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut filter = vitral::logs::Filter { limit: 100, ..Default::default() };
    let (mut follow, mut as_json) = (false, false);
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value\n{LOGS_USAGE}"));
        match arg.as_str() {
            "--function" | "-f" => filter.function = Some(value("--function")?),
            "--tenant" | "-t" => filter.tenant = Some(value("--tenant")?),
            "--level" | "-l" => {
                let text = value("--level")?;
                filter.level = Some(vitral::logs::Level::parse(&text).ok_or_else(|| format!("--level: {text:?}\n{LOGS_USAGE}"))?);
            }
            "--since" | "-s" => filter.since_ms = Some(vitral::logs::parse_since(&value("--since")?)?),
            "--limit" | "-n" => {
                filter.limit = value("--limit")?.parse().map_err(|_| format!("--limit: a number\n{LOGS_USAGE}"))?
            }
            "--follow" => follow = true,
            "--json" => as_json = true,
            _ => return Err(LOGS_USAGE.into()),
        }
    }
    let database_url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let (pool, _opts) = vitral::db::pool_for(&database_url, "public").await?;
    vitral::db::apply_schema(&pool).await?;
    // Per batch, with `flush` (otherwise, with output to a pipe, `--follow` holds lines back) and
    // without panicking if the other side closed (`vitral logs | head`).
    let print = |rows: &[vitral::logs::Entry]| -> Result<bool, String> {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        let mut text = String::new();
        for row in rows {
            if as_json {
                text.push_str(&serde_json::to_string(row).unwrap_or_default());
            } else {
                // A line break in the message would look like another log line.
                let message = row.message.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r");
                text.push_str(&format!(
                    "{} {:<5} {} {}{} {}",
                    row.ts,
                    row.level.to_uppercase(),
                    row.function,
                    row.kind,
                    row.tenant.as_deref().map(|t| format!(" [{t}]")).unwrap_or_default(),
                    message
                ));
            }
            text.push('\n');
        }
        match out.write_all(text.as_bytes()).and_then(|_| out.flush()) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    };
    filter.settled = follow;
    let page = vitral::logs::query(&pool, &filter).await?;
    if !print(&page.rows)? || !follow {
        return Ok(());
    }
    filter.after_id = Some(page.cursor);
    filter.since_ms = None;
    filter.limit = 1000;
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let page = vitral::logs::query(&pool, &filter).await?;
        filter.after_id = Some(page.cursor);
        if !print(&page.rows)? {
            return Ok(());
        }
    }
}
