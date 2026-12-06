//! `vitral access check [DIR] [--strict]`: lists the `access` of every public function in some scenes,
//! with a suggestion where it is missing, without starting the server. Needs Postgres.
//!
//! The listing tests use `access::check_dir` with their own schema; the binary tests
//! (`--strict`, the repo) run it the way CI does, against the `public` schema of `DATABASE_URL`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use vitral::access::{self, Report};
use vitral::db;

static SEQ: AtomicUsize = AtomicUsize::new(0);
/// Each `vitral access check` applies the `public` schema: two at once on a fresh database collide
/// (23505 on `pg_type`). They run one at a time, whether or not an earlier test failed.
static BIN: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Temporary folder with the given scenes (`(file, text)`); removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(files: &[(&str, &str)]) -> Self {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("vitral-access-check-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        for (name, text) in files {
            std::fs::write(path.join(name), text).unwrap();
        }
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `check_dir` on its own schema (like the harness), dropped when done.
async fn check(dir: &Path) -> Result<Report, String> {
    let url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
    let admin = db::admin_pool(&url).await?;
    let schema = db::schema_name();
    db::create_schema(&admin, &schema).await?;
    let out = match db::pool_for_app(&url, &schema, &schema).await {
        Ok((pool, _)) => {
            let out = access::check_dir(&pool, dir).await;
            pool.close().await;
            out
        }
        Err(err) => Err(err),
    };
    let _ = db::drop_schema(&admin, &schema).await;
    out
}

/// The listing lines: name → (kind, mode, detail).
fn rows(text: &str) -> BTreeMap<String, (String, String, String)> {
    text.lines()
        .filter(|l| l.contains('\t'))
        .map(|l| {
            let cols: Vec<&str> = l.split('\t').collect();
            assert_eq!(cols.len(), 4, "four columns: {l:?}");
            (cols[0].to_string(), (cols[1].to_string(), cols[2].to_string(), cols[3].to_string()))
        })
        .collect()
}

const MODES: &str = r#"
query("qMember", { args: { tenantId: v.string() }, access: "member", handler: async (ctx, args) => 1 });
query("qAdmin", { args: { tenantId: v.string() }, access: "admin", handler: async (ctx, args) => 1 });
query("qRole", { args: { tenantId: v.string() }, access: { role: ["editor", "owner"] }, handler: async (ctx, args) => 1 });
query("qSelf", { args: { tenantId: v.string() }, access: "self", handler: async (ctx, args) => 1 });
query("qUser", { args: {}, access: "user", handler: async (ctx, args) => 1 });
query("qServer", { args: {}, access: "server", handler: async (ctx, args) => 1 });
mutation("mProject", { args: {}, access: "project", handler: async (ctx, args) => 1 });
query("qPublic", { args: {}, access: { public: "open list of plans" }, handler: async (ctx, args) => 1 });
mutation("mCustom", { args: {}, access: { custom: "the guard lives in the handler" }, handler: async (ctx, args) => 1 });
httpAction({ path: "/hook", method: "POST", access: { public: "webhook signed with HMAC" }, handler: async (ctx, req) => ({ status: 200, body: "ok" }) });
internalMutation("internalOne", { args: {}, handler: async (ctx, args) => 1 });
query("noAccess", { args: { tenantId: v.string() }, handler: async (ctx, args) => 1 });
mutation("noAccessNoTenant", { args: {}, handler: async (ctx, args) => 1 });
action("publicAction", { args: {}, handler: async (ctx, args) => 1 });
action("actionUser", { args: {}, access: "user", handler: async (ctx, args) => 1 });
"#;

#[tokio::test]
async fn access_check_lists_modes_and_gaps() {
    let dir = Dir::new(&[("a.ts", MODES)]);
    let report = check(dir.path()).await.unwrap();
    let text = report.render(false);
    let rows = rows(&text);
    let at = |name: &str| rows.get(name).unwrap_or_else(|| panic!("missing the line for {name}:\n{text}")).clone();
    let (kind, mode, _) = at("qMember");
    assert_eq!((kind.as_str(), mode.as_str()), ("query", "member"));
    assert_eq!(at("qAdmin").1, "admin");
    let (_, mode, detail) = at("qRole");
    assert_eq!((mode.as_str(), detail.as_str()), ("role", r#"["editor", "owner"]"#));
    assert_eq!(at("qSelf").1, "self");
    assert_eq!(at("qUser").1, "user");
    assert_eq!(at("qServer").1, "server");
    assert_eq!(at("mProject"), ("mutation".into(), "project".into(), "-".into()));
    assert_eq!(at("qPublic").2, "open list of plans");
    assert_eq!(at("mCustom").1, "custom");
    assert_eq!(at("http:POST /hook"), ("httpAction".into(), "public".into(), "webhook signed with HMAC".into()));
    // Internal functions are not public.
    assert!(!rows.contains_key("internalOne"), "{text}");
    // Anything missing shows as MISSING, with a non-empty suggestion.
    for name in ["noAccess", "noAccessNoTenant", "publicAction"] {
        let (_, mode, detail) = at(name);
        assert_eq!(mode, "MISSING", "{name}");
        assert!(!detail.trim().is_empty() && detail != "-", "{name}: {detail:?}");
    }
    // A public action is a public function like the others: it lists its mode, or is missing it.
    assert_eq!(at("publicAction").0, "action");
    assert_eq!(at("actionUser"), ("action".into(), "user".into(), "-".into()));
    assert!(at("noAccess").2.contains("member"), "with tenantId it suggests member: {text}");
    assert!(report.has_problems());
    assert_eq!(report.missing.len(), 3);
    // The summary counts by mode.
    let summary = text.lines().last().unwrap();
    assert!(summary.starts_with("summary: 14 public functions"), "{summary}");
    for part in ["member=1", "admin=1", "role=1", "self=1", "user=2", "server=1", "project=1", "public=2", "custom=1", "without access=3"] {
        assert!(summary.contains(part), "{part} in {summary}");
    }
    // Without GITHUB_ACTIONS there are no annotations; with it, one per function that is missing access.
    assert!(!text.contains("::warning"));
    let annotated = report.render(true);
    let warnings: Vec<&str> = annotated.lines().filter(|l| l.starts_with("::warning title=access::")).collect();
    assert_eq!(warnings.len(), 3, "{annotated}");
    assert!(warnings.iter().any(|w| w.contains("noAccess does not declare access")));
    assert!(warnings.iter().any(|w| w.contains("publicAction does not declare access")));
}

const SUGGEST: &str = r#"
query("byMember", {
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return 1;
  },
});
mutation("byRole", {
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId, { role: "admin" });
    return 1;
  },
});
mutation("byRoles", {
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId, { role: ["editor", "owner"] });
    return 1;
  },
});
// vitral:public — the catalog is open, the public page reads it
query("withTag", {
  args: { tenantId: v.string() },
  handler: async (ctx, args) => 1,
});
mutation("projectOnly", {
  args: {},
  handler: async (ctx, args) => {
    const key = ctx.auth.serverKey();
    if (key === null || key.tenantId !== null) throw new Error("no access");
    if (key.tenantId === null) return 1;
    return 2;
  },
});
query("serverOnly", {
  args: {},
  handler: async (ctx, args) => {
    if (ctx.auth.kind !== "server") throw new Error("no access");
    return 1;
  },
});
action("send", { args: {}, handler: async (ctx, args) => 1 });
httpAction({
  path: "/signed",
  method: "POST",
  handler: async (ctx, req) => {
    const ok = ctx.crypto.hmacSha256("s", await req.text());
    return { status: ok ? 200 : 401, body: "" };
  },
});
httpAction({
  path: "/other",
  method: "GET",
  handler: async (ctx, req) => ({ status: 200, body: "" }),
});
query("nothing", { args: {}, handler: async (ctx, args) => 1 });
"#;

#[tokio::test]
async fn access_check_suggests() {
    let dir = Dir::new(&[("a.ts", SUGGEST)]);
    let report = check(dir.path()).await.unwrap();
    let text = report.render(false);
    let rows = rows(&text);
    let detail = |name: &str| rows.get(name).unwrap_or_else(|| panic!("{name}:\n{text} is required")).2.clone();
    for name in rows.keys() {
        assert_eq!(rows[name].1, "MISSING", "{name} does not declare access");
    }
    assert!(detail("byMember").contains(r#"access: "member""#), "{text}");
    assert!(detail("byRole").contains(r#"access: { role: ["admin"] }"#), "{text}");
    assert!(detail("byRoles").contains(r#"access: { role: ["editor", "owner"] }"#), "{text}");
    let marked = detail("withTag");
    assert!(marked.contains("custom") && marked.contains("the catalog is open"), "{marked}");
    assert!(detail("projectOnly").contains(r#"access: "project""#), "{text}");
    assert!(detail("serverOnly").contains(r#"access: "server""#), "{text}");
    assert!(detail("send").contains("access: \"user\""), "{text}");
    assert!(detail("http:POST /signed").contains(r#"public: "signed webhook""#), "{text}");
    // No evidence, no guessing: the general advice remains.
    let general = detail("nothing");
    assert!(general.contains("access: \"user\"") && !general.contains("access: \"member\""), "{general}");
    assert!(detail("http:GET /other").contains("access"), "{text}");
    assert!(!detail("http:GET /other").contains("signed webhook\" }"), "{text}");
}

fn bin(args: &[&str]) -> std::process::Output {
    run(args, false)
}

fn run(args: &[&str], github: bool) -> std::process::Output {
    let _one_at_a_time = BIN.lock().unwrap_or_else(|e| e.into_inner());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_vitral"));
    cmd.args(args).env_remove("SCENES_DIR");
    if github {
        cmd.env("GITHUB_ACTIONS", "true");
    } else {
        cmd.env_remove("GITHUB_ACTIONS");
    }
    cmd.output().expect("run vitral")
}

#[test]
fn access_check_strict_exits_with_error() {
    let missing = Dir::new(&[("a.ts", "query(\"open\", { args: {}, handler: async (ctx, args) => 1 });\n")]);
    let clean = Dir::new(&[("a.ts", "query(\"closed\", { args: {}, access: \"user\", handler: async (ctx, args) => 1 });\n")]);
    let action = Dir::new(&[(
        "a.ts",
        "query(\"closed\", { args: {}, access: \"user\", handler: async (ctx, args) => 1 });\naction(\"pub\", { args: {}, handler: async (ctx, args) => 1 });\n",
    )]);
    let path = |d: &Dir| d.path().to_str().unwrap().to_string();

    // Without --strict it warns but exits with 0.
    let out = bin(&["access", "check", &path(&missing)]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("open\tquery\tMISSING\t"), "{stdout}");

    // With --strict, a function without access (an action too) exits with an error; the clean one with 0.
    for dir in [&missing, &action] {
        let out = bin(&["access", "check", &path(dir), "--strict"]);
        assert!(!out.status.success(), "should have failed: {}", String::from_utf8_lossy(&out.stdout));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--strict"), "{stderr}");
        // The listing is still printed, before the error.
        assert!(String::from_utf8_lossy(&out.stdout).contains("MISSING"));
    }
    let out = bin(&["access", "check", "--strict", &path(&clean)]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("closed\tquery\tuser\t-"));

    // GITHUB_ACTIONS=true adds the annotations.
    let out = run(&["access", "check", &path(&missing)], true);
    assert!(String::from_utf8_lossy(&out.stdout).contains("::warning title=access::open does not declare access"));

    // Wrong usage and unknown command (CI looks for this text on old engines).
    let out = bin(&["access", "other"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage: vitral access check"));
    let out = bin(&["no-such-command"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown command: no-such-command"));
}

#[test]
fn access_check_repo_is_clean() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dirs = [
        "scenes",
        "templates/scenes-repo/scenes",
        "templates/crm/scenes",
        "templates/booking/scenes",
        "templates/dev/scenes",
    ];
    for rel in dirs {
        let out = bin(&["access", "check", root.join(rel).to_str().unwrap(), "--strict"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "[{rel}] --strict fails:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!stdout.contains("MISSING\t"), "[{rel}] {stdout}");
        assert!(stdout.contains("without access=0"), "[{rel}] {stdout}");
    }
}
