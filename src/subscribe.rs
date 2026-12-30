use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::sequence::Kick;
use serde_json::{Map, Value};
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::{mpsc, watch};

use crate::anno::{self, Read};
use crate::auth::{AuthConfig, Identity};
use crate::db::{self, Mode, Session};
use crate::exec;
use crate::isolate::{CallFail, Pool};
use crate::jobs;
use crate::limits::FANOUT_POLL;
use crate::mutate::{self, MutOut};
use crate::query::{self, QueryOut};
use crate::registry::Registry;
use crate::script;

/// Outbound queue of a WebSocket. A successful `send` is counted on the engine; the writer
/// subtracts when it takes a message (`Engine::note_ws_out_taken`). The difference is only for
/// observation: the full-queue cutoff still looks at `out_rx.len()`.
#[derive(Clone)]
pub struct Outbound {
    tx: mpsc::UnboundedSender<String>,
    enqueued: Arc<std::sync::atomic::AtomicU64>,
}

impl Outbound {
    pub(crate) fn channel(
        enqueued: Arc<std::sync::atomic::AtomicU64>,
    ) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx, enqueued }, rx)
    }

    /// The increment comes after the `send`: the message is already in the queue. If the
    /// writer takes it before it is counted, the observed depth is short for an
    /// instant and never above the real one.
    pub(crate) fn send(&self, message: String) -> Result<(), mpsc::error::SendError<String>> {
        self.tx.send(message)?;
        self.enqueued
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

struct Sub {
    /// Internal key: connection + client id. Two connections with the same id don't collide.
    id: String,
    /// The id the client sent; it is the one carried in the responses.
    client_id: String,
    fn_name: String,
    args: Value,
    identity: Option<Identity>,
    reads: Vec<Read>,
    visto: i64,
    dirty: bool,
    /// The first commit that made it dirty and has not been delivered yet (commit -> send metric).
    dirty_since: Option<i64>,
    /// The last run did not read `ctx.auth`: the fanout groups it with others that have the
    /// same arguments, even from other users (one re-run for all of them).
    shared: bool,
    /// Tenant charged for the time of the fanout re-runs.
    tenant: String,
    /// `process.env` generation it last ran with (see `envvars.rs`): if it changes, the
    /// fanout runs it again even when no commit touches it. It also moves when a deploy
    /// installs new scene code (`Scenes::generation`).
    env_gen: u64,
    tx: Outbound,
    /// Slot in the tenant's subscription cap; freed when the subscription is removed.
    _slot: Option<crate::quota::Slot>,
}

struct Live {
    ultimo_visto: i64,
    subs: HashMap<String, Sub>,
    draining: bool,
    pending: bool,
    /// Which table-wide external changes wait for a later wake (`extwide.rs`).
    wide: crate::extwide::WideGate,
}

/// The external caller (HTTP or WebSocket).
#[derive(Clone, Debug)]
pub enum Principal {
    /// Server key `vtk_…`. No user identity; scoped if the key has a scope.
    Server(Option<String>),
    /// Verified JWT of an end user.
    User(Identity),
}

pub fn server_identity(scope: Option<&str>) -> Identity {
    Identity {
        value: serde_json::json!({ "$serverKey": { "tenantId": scope } }),
        exp: u64::MAX / 2,
        sid: None,
    }
}

impl Principal {
    /// Tenant used for metering and limits (see `tenants::tenant_of`).
    pub fn tenant<'a>(&'a self, args: &'a Value) -> &'a str {
        match self {
            Self::Server(Some(scope)) => crate::tenants::tenant_of(args, Some(scope)),
            _ => crate::tenants::tenant_of(args, None),
        }
    }

    /// The scene receives the key as `{"$serverKey": {"tenantId"}}`; the script keeps it apart
    /// from the user identity (getUserIdentity stays null). A JWT cannot carry that key:
    /// `identity_from` only copies claims from a fixed list.
    fn identity(&self) -> Option<Identity> {
        match self {
            Self::Server(scope) => Some(server_identity(scope.as_deref())),
            Self::User(identity) => Some(identity.clone()),
        }
    }

    /// Owner of an `idempotencyKey`. Two server keys with the same scope share a
    /// namespace: `Server` stores the scope, not the key id.
    /// A user uses `tokenIdentifier`. If it is missing or empty, `issuer|subject`.
    /// With neither there is no owner and the key is rejected. A shared `""` would
    /// put all those users in the same namespace.
    pub fn key_owner(&self) -> Result<String, &'static str> {
        match self {
            Self::User(identity) => user_principal(&identity.value).ok_or(NO_PRINCIPAL),
            Self::Server(None) => Ok("server:*".to_string()),
            Self::Server(Some(scope)) => Ok(format!("server:{scope}")),
        }
    }
}

const NO_PRINCIPAL: &str = "idempotencyKey without a principal";

/// Non-empty text of a claim. An empty string counts as absent.
fn claim_text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    match value.get(key).and_then(Value::as_str) {
        Some(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

fn user_principal(value: &Value) -> Option<String> {
    if let Some(token) = claim_text(value, "tokenIdentifier") {
        return Some(token.to_string());
    }
    let issuer = claim_text(value, "issuer")?;
    let subject = claim_text(value, "subject")?;
    Some(format!("{issuer}|{subject}"))
}

enum Prepared {
    Replay(MutOut),
    Ready(crate::idempotency::KeyScope),
}

pub struct Engine {
    auth: AuthConfig,
    /// Auth and admin settings (admin token, master key, proxies, OAuth…). Read once at startup.
    auth_admin: crate::auth_config::AuthAdminConfig,
    /// Keys of the user handles, derived from the master key.
    handle_keys: crate::auth_admin::HandleKeys,
    pool: PgPool,
    /// Separate pool for the fanout (see `limits::fanout_limits`).
    fanout_pool: PgPool,
    /// Connections for client queries (see `new`).
    query_pool: PgPool,
    /// Concurrent groups in the fanout. Set at startup together with `fanout_pool`: never more
    /// groups than that pool has connections.
    fanout_limit: usize,
    file_root: PathBuf,
    scenes: Arc<script::Scenes>,
    registry: Arc<Mutex<Registry>>,
    isolates: Arc<Pool>,
    live: Mutex<Live>,
    fanout_counts: Mutex<HashMap<String, u64>>,
    kick: Arc<Kick>,
    cancel: watch::Sender<bool>,
    /// Bumped on every `NOTIFY keys_revoked` (and when the LISTEN reconnects, in case one was lost).
    /// A socket with a server key revalidates it when this changes.
    key_gen: std::sync::atomic::AtomicU64,
    /// Only `NOTIFY keys_revoked`. Reconnecting the LISTEN does not touch it, nor does the
    /// `WS_KEY_RECHECK_SECS` deadline: that is how the notification is told apart from the safety net.
    key_revoked_notes: std::sync::atomic::AtomicU64,
    /// WebSocket closes with 1008 because the outbound queue exceeded the cap.
    ws_queue_closes: std::sync::atomic::AtomicU64,
    /// Messages already pushed onto some connection's outbound queue.
    ws_out_enqueued: Arc<std::sync::atomic::AtomicU64>,
    /// Of those, the ones a writer has already taken. The difference is the observed depth.
    ws_out_taken: std::sync::atomic::AtomicU64,
    /// Wakes the `process.env` reload (`NOTIFY vitral_env` or LISTEN reconnect).
    env_kick: tokio::sync::Notify,
    /// `GET /admin/export` in progress in this process (one at a time; see `admin.rs`).
    export_busy: Arc<std::sync::atomic::AtomicBool>,
    /// `VITRAL_ACCESS` this engine started with.
    access: crate::access::Mode,
    /// This engine runs jobs and owns the `crons` table (a deploy syncs crons only then).
    worker: bool,
    /// Scenes source (`dir` or `push`), the live bundle and the last deploy failure.
    deploys: crate::deploy::Tracker,
    /// Cap on a client's concurrent action calls, so jobs and crons keep isolates and workers.
    client_actions: crate::action_slots::ClientSlots,
    /// `VITRAL_EXTERNAL_WRITES` is on for this engine.
    ext_enabled: bool,
    /// Semaphores and test hooks of `/admin/data/*`.
    data_browser: crate::databrowse::DataBrowser,
    /// Slots of `POST /admin/auth/import`.
    imports: crate::auth_admin::ImportState,
    /// See [`Engine::test_fail_next_admin_settle`].
    admin_settle_fail: std::sync::atomic::AtomicBool,
    /// See [`Engine::arm_session_gap`].
    #[cfg(debug_assertions)]
    session_gap: session_gap::Gate,
}

impl Engine {
    /// Starts with the `VITRAL_ACCESS` mode (`warn` if unset).
    pub async fn boot(
        pool: PgPool,
        scenes_dir: &Path,
        worker: bool,
        file_root: PathBuf,
    ) -> Result<Arc<Self>, String> {
        let access = crate::access::Mode::from_env()?;
        let source = crate::deploy::ScenesSource::from_env()?;
        Self::boot_with_source(pool, scenes_dir, worker, file_root, access, source).await
    }

    /// `boot` with the given access mode. The mode belongs to this engine, not to a global
    /// variable: tests start several engines in one process. Always loads the scenes from `scenes_dir`
    /// (`ScenesSource::Dir`).
    pub async fn boot_with(
        pool: PgPool,
        scenes_dir: &Path,
        worker: bool,
        file_root: PathBuf,
        access: crate::access::Mode,
    ) -> Result<Arc<Self>, String> {
        let source = crate::deploy::ScenesSource::Dir;
        Self::boot_with_source(pool, scenes_dir, worker, file_root, access, source).await
    }

    /// `boot_with` with the scenes source as a parameter, like `access` (tests run several
    /// engines in one process, so it is not read from the environment here).
    ///
    /// - `Dir`: the scenes of `scenes_dir`; no function registered is a boot error.
    /// - `Push`: the latest bundle of `scene_bundles`, or none. An empty registry is fine. If the
    ///   stored bundle no longer loads (for example `VITRAL_ACCESS` became `enforce`), the engine
    ///   boots empty and reports the error in `GET /admin/functions`, so a fixed bundle can still
    ///   be pushed.
    ///
    /// `auth.config.json` and `limits.json` come from `scenes_dir` in both modes.
    pub async fn boot_with_source(
        pool: PgPool,
        scenes_dir: &Path,
        worker: bool,
        file_root: PathBuf,
        access: crate::access::Mode,
        source: crate::deploy::ScenesSource,
    ) -> Result<Arc<Self>, String> {
        let ext = crate::extwrites::Config::from_env()?;
        Self::boot_with_ext(pool, scenes_dir, worker, file_root, access, source, ext).await
    }

    /// `boot_with_source` with the external-writes configuration as a parameter (the process
    /// reads `VITRAL_EXTERNAL_WRITES`; tests start several engines in one process and pass it).
    /// Off: the capture objects are removed if an earlier run left them. On: they are installed
    /// or upgraded before the first query runs.
    pub async fn boot_with_ext(
        pool: PgPool,
        scenes_dir: &Path,
        worker: bool,
        file_root: PathBuf,
        access: crate::access::Mode,
        source: crate::deploy::ScenesSource,
        ext: crate::extwrites::Config,
    ) -> Result<Arc<Self>, String> {
        // `VITRAL_NODE` unset is no Node: nothing starts, and the engine boots as it always did.
        let node = crate::node::runtime::NodeRuntime::from_env()?;
        let clock = crate::clock::system();
        Self::boot_with_node(pool, scenes_dir, worker, file_root, access, source, ext, node, clock).await
    }

    /// `boot_with_ext` with the Node tier as a parameter, like `ext` (tests start several engines
    /// in one process, so they do not read `VITRAL_NODE`), and the clock that times the rounds of
    /// the alerts and of the external-writes watchdog (the system's, except in tests).
    #[allow(clippy::too_many_arguments)]
    pub async fn boot_with_node(
        pool: PgPool,
        scenes_dir: &Path,
        worker: bool,
        file_root: PathBuf,
        access: crate::access::Mode,
        source: crate::deploy::ScenesSource,
        ext: crate::extwrites::Config,
        node: crate::node::runtime::NodeRuntime,
        clock: Arc<dyn crate::clock::Clock>,
    ) -> Result<Arc<Self>, String> {
        let auth_admin = crate::auth_config::AuthAdminConfig::from_env();
        Self::boot_with_config(
            pool, scenes_dir, worker, file_root, access, source, ext, node, clock, auth_admin, None,
        )
        .await
    }

    /// `boot_with_node` with the auth and admin settings as a parameter (the process reads them
    /// from the environment there, once; tests pass their own), and the alerts. `alerts: None` is
    /// what the process does: `alerts::from_env`, which leaves them off without `VITRAL_ALERTS`.
    #[allow(clippy::too_many_arguments)]
    pub async fn boot_with_config(
        pool: PgPool,
        scenes_dir: &Path,
        worker: bool,
        file_root: PathBuf,
        access: crate::access::Mode,
        source: crate::deploy::ScenesSource,
        ext: crate::extwrites::Config,
        node: crate::node::runtime::NodeRuntime,
        clock: Arc<dyn crate::clock::Clock>,
        auth_admin: crate::auth_config::AuthAdminConfig,
        alerts: Option<crate::alerts::Config>,
    ) -> Result<Arc<Self>, String> {
        use crate::deploy::ScenesSource;
        std::fs::create_dir_all(&file_root)
            .map_err(|err| format!("file directory: {err}"))?;
        crate::files::init_store()?;
        db::apply_schema(&pool).await?;
        crate::extwrites::ensure(&pool, &ext).await?;
        // Document rows with a reserved name: warn and continue. The export is what fails.
        // If the scan does not finish (`statement_timeout`) or another query fails, the same
        // `could not check` warning is logged and startup continues.
        if let Err(err) = crate::auth_area::warn_stranded_documents(&pool).await {
            eprintln!("vitral: warning: could not check reserved tables in documents: {err}");
        }
        // `process.env` before evaluating the scenes: scene top-level code can read it too.
        let env = crate::envvars::load_as(&pool, &auth_admin.master_key).await?;
        let mut auth = AuthConfig::load(scenes_dir)?;
        // Before any task: if the issuer fails, no stray writer or worker is left behind.
        auth.activate_native(&pool, &auth_admin).await?;
        let mut boot_error = None;
        let (mut units, mut applied_at) = match source {
            // `SCENES_DIR` is the app unit alone.
            ScenesSource::Dir => (crate::deploy::Units::app(script::load_dir(scenes_dir)?), None),
            // The stored units list (a row from before `units` is the app unit alone).
            ScenesSource::Push => match crate::deploy::latest(&pool).await? {
                Some(bundle) => match bundle.units {
                    Ok(units) => (units, Some(bundle.applied_at)),
                    Err(err) => {
                        eprintln!("vitral: the stored scene bundle does not load; booting with no functions: {err}");
                        boot_error = Some(format!("the stored bundle did not load at boot: {err}"));
                        (crate::deploy::Units::app(""), None)
                    }
                },
                None => (crate::deploy::Units::app(""), None),
            },
        };
        let scenes = Arc::new(script::Scenes::new(units.scene_js(), env));
        scenes.set_node(Arc::new(node));
        scenes.node().install(units.node_module());
        scenes.set_access_enforce(access.is_enforce());
        scenes.set_log_writer(crate::logs::Writer::spawn(&pool));
        let limits_file = crate::quota::file_path(scenes_dir);
        crate::quota::install(crate::quota::load(&limits_file)?);
        auth.refresh_all().await;
        let registry = Arc::new(Mutex::new(Registry::default()));
        let action_isolates = crate::limits::env_usize(
            "VITRAL_ACTION_ISOLATES",
            crate::limits::action_isolates_default(),
        );
        let isolates = Arc::new(Pool::new(
            crate::limits::env_usize("VITRAL_ISOLATES", 4),
            action_isolates,
        ));
        let client_actions = crate::action_slots::ClientSlots::sized(
            action_isolates,
            scenes.node().pool().map_or(0, |pool| pool.workers()),
        );
        // Registration, `access` (a warning in `warn`, an error in `enforce`) and crons, before
        // touching indexes, crons or workers: an engine that fails to start leaves nothing half done.
        let crons = match load_checked(&pool, &isolates, &scenes, &units, &registry, access).await {
            Ok(crons) => crons,
            Err(err) if source == ScenesSource::Push => {
                let err = err.message();
                eprintln!("vitral: the stored scene bundle does not load; booting with no functions: {err}");
                *registry.lock().map_err(|_| "registry lock poisoned".to_string())? = Registry::default();
                units = crate::deploy::Units::app("");
                scenes.install_js(units.scene_js());
                scenes.node().install(None);
                applied_at = None;
                boot_error = Some(format!("the stored bundle did not load at boot: {err}"));
                Vec::new()
            }
            Err(err) => return Err(err.message()),
        };
        if source == ScenesSource::Dir
            && registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?
                .is_empty()
        {
            return Err("no function was registered".into());
        }
        let plan = registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?
            .plan();
        crate::search::prepare(&pool, &plan).await?;
        let declared = registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?
            .all_indexes();
        crate::indexes::prepare(&pool, &declared).await?;
        // Read-only SQL views: only if someone created a reader. If they fail, the engine starts
        // anyway and the views stay as they were.
        {
            let snapshot = registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?
                .clone();
            if let Err(err) = crate::sqlread::sync_on_boot(&pool, &snapshot).await {
                eprintln!("vitral: read-only SQL views not updated: {err}");
            }
            // Without the locks the engine cannot continue: the message names `vitral_engine`.
            // Any other hardening failure is logged inside `on_boot` and startup continues.
            crate::sqlharden::on_boot(&pool).await?;
        }
        // Crons were already validated (`load_checked`); only an engine with a worker touches the table.
        if worker {
            crate::crons::sync(&pool, &crons).await?;
        }
        let ultimo_visto: i64 =
            sqlx::query_scalar("SELECT coalesce(max(num), 0)::bigint FROM commits")
                .fetch_one(&pool)
                .await
                .map_err(|err| err.to_string())?;
        let (cancel, _rx) = watch::channel(false);
        let (fanout_limit, fanout_conns) = crate::limits::fanout_limits();
        let fanout_pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(crate::limits::acquire_timeout())
            .max_connections(fanout_conns as u32)
            .min_connections(0)
            .connect_lazy_with((*pool.connect_options()).clone());
        // Client queries (and bringing a new subscription up to date) use their own pool
        // (`VITRAL_QUERY_POOL_SIZE`): `DATABASE_POOL_SIZE` is left for mutations, so they
        // don't wait behind reads.
        let query_pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(crate::limits::acquire_timeout())
            .max_connections(
                crate::limits::env_usize("VITRAL_QUERY_POOL_SIZE", crate::limits::QUERY_POOL_SIZE)
                    .clamp(1, 256) as u32,
            )
            .min_connections(0)
            .connect_lazy_with((*pool.connect_options()).clone());
        // The hash of the live units list (in dir mode the app unit alone): the same `sha256` a
        // deploy of it stores.
        let deploys = crate::deploy::Tracker::new(source, &units, applied_at, boot_error);
        auth_admin.trusted_proxy.note_closed();
        auth_admin.oauth.note_closed(auth.has_method("google"), auth.has_method("github"), auth.has_method("claude"));
        let engine = Arc::new(Self {
            auth,
            handle_keys: crate::auth_admin::HandleKeys::new(auth_admin.master_key.clone().ok().flatten()),
            auth_admin,
            pool,
            query_pool,
            fanout_pool,
            fanout_limit,
            file_root,
            scenes,
            registry,
            isolates,
            live: Mutex::new(Live {
                ultimo_visto,
                subs: HashMap::new(),
                draining: false,
                pending: false,
                wide: crate::extwide::WideGate::new(ext.global_min_secs),
            }),
            fanout_counts: Mutex::new(HashMap::new()),
            kick: Arc::new(Kick::new()),
            cancel,
            key_gen: std::sync::atomic::AtomicU64::new(0),
            key_revoked_notes: std::sync::atomic::AtomicU64::new(0),
            ws_queue_closes: std::sync::atomic::AtomicU64::new(0),
            ws_out_enqueued: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            ws_out_taken: std::sync::atomic::AtomicU64::new(0),
            env_kick: tokio::sync::Notify::new(),
            export_busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            access,
            worker,
            deploys,
            client_actions,
            ext_enabled: ext.enabled(),
            data_browser: crate::databrowse::DataBrowser::from_env(),
            imports: Default::default(),
            admin_settle_fail: std::sync::atomic::AtomicBool::new(false),
            #[cfg(debug_assertions)]
            session_gap: Default::default(),
        });
        crate::sequence::spawn(
            engine.pool.clone(),
            engine.kick.clone(),
            engine.cancel.subscribe(),
        );
        // Only with the external-writes feature on: rebuilds the index, search and vector entries
        // of rows written straight to Postgres.
        crate::extreconcile::spawn(
            engine.pool.clone(),
            engine.registry.clone(),
            engine.kick.clone(),
            &ext,
            engine.cancel.subscribe(),
        );
        // The same: checks now and then that the capture is still in place and puts it back.
        crate::extwatchdog::spawn(
            engine.pool.clone(),
            engine.kick.clone(),
            &ext,
            clock.clone(),
            engine.cancel.subscribe(),
        )
        .await;
        spawn_listener(engine.clone());
        spawn_env_watch(engine.clone());
        spawn_sweeper(engine.clone());
        spawn_expiry(engine.clone());
        crate::sqlharden::spawn_watcher(engine.pool.clone(), engine.cancel.subscribe());
        crate::quota::spawn(&engine.pool, limits_file, engine.cancel.subscribe());
        // Scheduled backups (`VITRAL_BACKUP_CRON`): only an engine with a worker. An invalid
        // configuration fails startup (better than finding out there are no backups the night you need one).
        let backups = crate::backup::Config::from_env()?;
        if worker && backups.cron.is_some() {
            let url = std::env::var("DATABASE_URL")
                .map_err(|_| "VITRAL_BACKUP_CRON requires DATABASE_URL".to_string())?;
            let target = crate::backup::Target::of(&engine.pool, &url, &engine.file_root).await?;
            crate::backup::spawn(engine.pool.clone(), target, backups, engine.cancel.subscribe());
        }
        let alerts = match alerts {
            Some(cfg) => Some(cfg),
            None => crate::alerts::from_env()?,
        };
        if let Some(cfg) = alerts {
            crate::alerts::spawn(cfg, &engine.pool, engine.file_root.clone(), worker, clock, engine.cancel.subscribe());
        }
        if worker {
            // Job workers use their own pool (`VITRAL_JOB_POOL_SIZE`): with 32 loops claiming
            // jobs, they don't take connections away from client mutations and queries.
            let job_pool = sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(crate::limits::acquire_timeout())
                .max_connections(
                    crate::limits::env_usize("VITRAL_JOB_POOL_SIZE", crate::limits::JOB_POOL_SIZE)
                        .clamp(1, 256) as u32,
                )
                .min_connections(0)
                .connect_lazy_with((*engine.pool.connect_options()).clone());
            jobs::spawn(
                job_pool,
                engine.isolates.clone(),
                engine.scenes.clone(),
                engine.registry.clone(),
                engine.kick.clone(),
                engine.cancel.clone(),
            );
        }
        Ok(engine)
    }

    pub fn access_mode(&self) -> crate::access::Mode {
        self.access
    }

    /// Where this engine gets its scene code (`VITRAL_SCENES_SOURCE`).
    pub fn scenes_source(&self) -> crate::deploy::ScenesSource {
        self.deploys.source()
    }

    /// The deploy fields of `GET /admin/functions` (source, live bundle, last failure).
    pub fn deploy_status(&self) -> Value {
        self.deploys.status_json()
    }

    /// The live bundle's components, manifest and options (`GET /admin/components`).
    pub fn live_components(&self) -> Arc<Vec<crate::components::Installed>> {
        self.deploys.components()
    }

    /// `POST /admin/deploy` (push mode, development only). Validates the units (the app and its
    /// components) in a fresh registry with the same checks as boot, the component rules
    /// included; nothing changes if that fails. Then, with new
    /// mutations paused (in-flight ones finish first), reconciles search and indexes, stores the
    /// units, and swaps the scene JS and the registry together. After the swap it syncs the read-only SQL views
    /// and, on a worker, the `crons` table, and re-runs open subscriptions with the new code.
    ///
    /// `auth.config.json` and `limits.json` are not reloaded.
    pub async fn deploy(
        self: &Arc<Self>,
        units: crate::deploy::Units,
    ) -> Result<crate::deploy::Applied, crate::deploy::DeployError> {
        use crate::deploy::{DeployError, ScenesSource};
        if self.deploys.source() != ScenesSource::Push {
            return Err(DeployError::PushRequired);
        }
        let Some(_running) = self.deploys.begin() else {
            return Err(DeployError::InProgress);
        };
        let sha256 = units.sha256();
        let len = units.js_len();
        let out = if len > crate::deploy::MAX_BUNDLE_BYTES {
            Err(DeployError::TooLarge(len))
        } else {
            self.deploy_checked(units, &sha256).await
        };
        match &out {
            Ok(applied) => self.deploys.note_applied(applied),
            Err(err) => self.deploys.note_failed(&sha256, err),
        }
        out
    }

    /// `POST /admin/codegen` (push mode, development only): the first step of `deploy` and nothing
    /// else. Evaluates the units into a fresh registry with the same checks (registration, the
    /// component rules, `access`, crons) and returns that registry, for the codegen texts. It
    /// stores no bundle, swaps no code,
    /// pauses no writes, reconciles no index or search row and re-runs no subscription. It does not
    /// take the one-deploy-at-a-time slot and does not change `GET /admin/functions`.
    pub async fn codegen(&self, units: &crate::deploy::Units) -> Result<Registry, crate::deploy::DeployError> {
        use crate::deploy::{DeployError, ScenesSource};
        if self.deploys.source() != ScenesSource::Push {
            return Err(DeployError::PushRequired);
        }
        let len = units.js_len();
        if len > crate::deploy::MAX_BUNDLE_BYTES {
            return Err(DeployError::TooLarge(len));
        }
        let mut units = units.clone();
        self.analyze_node(&mut units).await?;
        Ok(self.evaluate_bundle(&units).await?.0)
    }

    /// Reads what the app unit's `"use node"` module exports, from a worker (`NodePool::analyze`),
    /// into `units`. Without Node the deploy is refused (`node_runtime_unavailable`): nothing
    /// could run the actions it would register.
    async fn analyze_node(&self, units: &mut crate::deploy::Units) -> Result<(), crate::deploy::DeployError> {
        use crate::deploy::{DeployError, NodeAction};
        let Some(node) = units.node_mut() else {
            return Ok(());
        };
        let runtime = self.scenes.node();
        let Some(workers) = runtime.pool() else {
            return Err(DeployError::NodeUnavailable(runtime.unavailable()));
        };
        let module = crate::node::pool::Artifact { hash: node.hash.clone(), source: node.source.clone() };
        let deadline = tokio::time::Instant::now() + crate::limits::REGISTER_LIMIT;
        let found = workers
            .analyze(&module, deadline)
            .await
            .map_err(|err| match err {
                // Not the developer's module: no free worker in time, or no runtime.
                crate::node::worker::NodeError::Busy => DeployError::NodeBusy(err.to_string()),
                crate::node::worker::NodeError::Unavailable(_) => DeployError::NodeUnavailable(runtime.unavailable()),
                err => DeployError::Invalid(format!("the node module did not load: {err}")),
            })?;
        node.actions = found
            .into_iter()
            .map(|d| NodeAction {
                name: d.name,
                args: d.args,
                returns: Some(d.returns).filter(|v| !v.is_null()),
                access: Some(d.access).filter(|v| !v.is_null()),
            })
            .collect();
        Ok(())
    }

    /// Evaluates `units` into a registry of its own with the boot checks. Touches nothing live.
    async fn evaluate_bundle(
        &self,
        units: &crate::deploy::Units,
    ) -> Result<(Registry, Vec<crate::crons::CronDecl>), crate::deploy::DeployError> {
        use crate::deploy::DeployError;
        let candidate = script::Scenes::new(units.scene_js(), (*self.scenes.env()).clone());
        candidate.set_access_enforce(self.access.is_enforce());
        let fresh = Arc::new(Mutex::new(Registry::default()));
        let crons = load_checked(&self.pool, &self.isolates, &candidate, units, &fresh, self.access).await?;
        let next = fresh
            .lock()
            .map_err(|_| DeployError::Store("registry lock poisoned".into()))?
            .clone();
        Ok((next, crons))
    }

    async fn deploy_checked(
        self: &Arc<Self>,
        mut units: crate::deploy::Units,
        sha256: &str,
    ) -> Result<crate::deploy::Applied, crate::deploy::DeployError> {
        use crate::deploy::DeployError;
        let closed = || DeployError::Store("registry lock poisoned".into());
        // 0. A Node module is analyzed first: its exports are registered like declarations.
        self.analyze_node(&mut units).await?;
        // 1. Validate in a registry of its own. The live code, registry and indexes stay as they are.
        let (next, crons) = self.evaluate_bundle(&units).await?;
        let components = Arc::new(units.installed());
        let plan = next.plan();
        let declared = next.all_indexes();
        // 2. New mutations wait (in-flight ones finish first): old code never runs against the new
        //    indexes, and new code never runs before its indexes exist.
        let applied_at = {
            let _paused = self.scenes.pause_writes().await;
            crate::search::prepare(&self.pool, &plan)
                .await
                .map_err(DeployError::Reconcile)?;
            crate::indexes::prepare(&self.pool, &declared)
                .await
                .map_err(DeployError::Reconcile)?;
            // Stored before the swap, which cannot fail: a crash in between boots this bundle.
            let (_, applied_at) = crate::deploy::store(&self.pool, sha256, &units)
                .await
                .map_err(DeployError::Store)?;
            // The registry lock is held across both, so no call reads the new registry and then
            // builds with the old JS. A query that read the old registry just before may build
            // with the new JS: it fails or returns once, and the drain below re-runs it.
            let mut live = self.registry.lock().map_err(|_| closed())?;
            *live = next.clone();
            self.scenes.install_js(units.scene_js());
            self.scenes.node().install(units.node_module());
            drop(live);
            // Subscriptions ran with the old generation (`Scenes::generation`): the drain re-runs
            // them. Scheduled here, before any later await, so a failure below cannot leave
            // subscribers on results of the old code (or of a function that is now internal).
            self.schedule_drain();
            applied_at
        };
        // 3. After the swap: the SQL views with the boot policy (the engine runs even if they
        //    fail), and the cron table only on a worker.
        let mut warnings = Vec::new();
        if let Err(err) = crate::sqlread::sync_on_boot(&self.pool, &next).await {
            eprintln!("vitral: deploy: read-only SQL views not updated: {err}");
            warnings.push(format!("read-only SQL views not updated: {err}"));
        }
        if self.worker
            && let Err(err) = crate::crons::sync(&self.pool, &crons).await
        {
            eprintln!("vitral: deploy: crons not synced: {err}");
            warnings.push(format!("crons not synced: {err}"));
        }
        Ok(crate::deploy::Applied {
            sha256: sha256.to_string(),
            applied_at,
            registry: next,
            warnings,
            components,
        })
    }

    pub fn auth(&self) -> &AuthConfig {
        &self.auth
    }

    pub fn auth_proxy(&self) -> &crate::auth_limits::TrustedProxy {
        &self.auth_admin.trusted_proxy
    }

    pub fn oauth(&self) -> &crate::auth_oauth::Settings {
        &self.auth_admin.oauth
    }

    /// The auth and admin settings this engine started with.
    pub fn auth_admin_config(&self) -> &crate::auth_config::AuthAdminConfig {
        &self.auth_admin
    }

    pub(crate) fn data_browser(&self) -> &crate::databrowse::DataBrowser {
        &self.data_browser
    }

    pub(crate) fn import_state(&self) -> &crate::auth_admin::ImportState {
        &self.imports
    }

    /// Makes numbering fail for the next admin action of this engine that commits (disable or
    /// revoke-all), after the commit. Only tests use it; when off, it changes nothing.
    #[doc(hidden)]
    pub fn test_fail_next_admin_settle(&self) {
        self.admin_settle_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Arms the pause for this engine's next native query, after it sees the open session and before
    /// it runs. The test revokes in between and resumes with `release`.
    #[cfg(debug_assertions)]
    pub fn arm_session_gap(&self) -> SessionGap {
        self.session_gap.arm()
    }

    pub(crate) fn handle_keys(&self) -> &crate::auth_admin::HandleKeys {
        &self.handle_keys
    }

    /// `internalMutation` with a null identity and a hook in the same transaction.
    pub async fn commit_auth_mutation(
        &self,
        name: &str,
        args: &Value,
        hook: &dyn crate::mutate::AttemptHook,
    ) -> Result<crate::mutate::MutOut, crate::isolate::CallFail> {
        crate::mutate::commit_with_hook(
            &self.pool,
            &self.isolates,
            &self.scenes,
            &self.registry,
            &self.kick,
            name,
            args,
            hook,
        )
        .await
    }

    pub fn registered_func(&self, name: &str) -> Result<Option<crate::registry::Func>, ()> {
        let registry = self.registry.lock().map_err(|_| ())?;
        Ok(registry.get(name).cloned())
    }

    /// Numbers the commits left by an already committed revocation and notifies the fanout.
    pub async fn settle_commits(&self, ids: &[i64]) -> Result<(), ()> {
        for id in ids {
            if self.kick.settle(&self.pool, *id).await.is_err() {
                self.kick.sequence_soon();
                eprintln!("vitral: auth: could not number the commit");
                return Err(());
            }
        }
        if !ids.is_empty() {
            self.kick.notify_one();
        }
        Ok(())
    }

    /// Native access token. Reused by other auth flows. Does not open a session.
    pub async fn issue_access_token(
        &self,
        sub: &str,
        sid: &str,
        profile: &Map<String, Value>,
    ) -> Result<String, String> {
        self.auth.issue_access_token(sub, sid, profile).await
    }

    /// Rotates the signing key in the database and reloads this process's copy.
    pub async fn rotate_signing_key(&self) -> Result<String, String> {
        self.auth.rotate_signing_key().await
    }

    /// Key revocation generation seen by this process.
    pub fn key_generation(&self) -> u64 {
        self.key_gen.load(std::sync::atomic::Ordering::Acquire)
    }

    fn bump_key_generation(&self) {
        self.key_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// `NOTIFY keys_revoked` seen by the LISTEN. Not bumped on reconnect or when the deadline expires.
    pub fn key_revocation_notifies(&self) -> u64 {
        self.key_revoked_notes
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The notification arrived: invalidates cached validations and records which path fired.
    fn note_key_revoked(&self) {
        self.bump_key_generation();
        self.key_revoked_notes
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Times a client was disconnected with 1008 because its queue was full.
    pub fn ws_queue_closes(&self) -> u64 {
        self.ws_queue_closes
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn note_ws_queue_close(&self) {
        self.ws_queue_closes
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Outbound messages the writers have not taken yet, summed across connections.
    /// `enqueued` is read before `taken`: if the writer takes one in between, the
    /// count drops and never ends up above the real queue.
    pub fn ws_out_queued(&self) -> u64 {
        let enqueued = self
            .ws_out_enqueued
            .load(std::sync::atomic::Ordering::Acquire);
        let taken = self
            .ws_out_taken
            .load(std::sync::atomic::Ordering::Acquire);
        enqueued.saturating_sub(taken)
    }

    pub(crate) fn ws_out_enqueued_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        Arc::clone(&self.ws_out_enqueued)
    }

    pub(crate) fn note_ws_out_taken(&self) {
        self.ws_out_taken
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Is the writes-made-directly-in-Postgres feature on (`VITRAL_EXTERNAL_WRITES`)?
    pub fn ext_enabled(&self) -> bool {
        self.ext_enabled
    }

    /// Export flag for `/admin/export`: whoever flips it from `false` to `true` holds it.
    pub(crate) fn export_busy(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.export_busy.clone()
    }

    /// The current version of `process.env` (used to redact values in logs).
    pub fn env_snapshot(&self) -> Arc<crate::envvars::Snapshot> {
        self.scenes.env()
    }

    /// Rereads `process.env` from the table. If it changed, subscriptions run again (a query
    /// that reads `process.env` is deterministic for a given version). `Ok(true)` if it changed.
    pub async fn reload_env(self: &Arc<Self>) -> Result<bool, String> {
        let next = crate::envvars::load_as(&self.pool, &self.auth_admin.master_key).await?;
        let changed = self.scenes.install_env(next);
        if changed {
            crate::metrics::bump(crate::metrics::Counter::EnvReloads, 1);
            self.schedule_drain();
        }
        Ok(changed)
    }

    pub fn file_root(&self) -> &Path {
        &self.file_root
    }

    pub(crate) fn live_notify(&self) -> &Kick {
        &self.kick
    }

    /// Requests a step from the background sequencer. It does not change number ordering:
    /// the loop already steps every second and whenever it gets a notification.
    pub fn sequence_soon(&self) {
        self.kick.sequence_soon();
    }

    pub fn shutting_down(&self) -> bool {
        *self.cancel.borrow()
    }

    /// Waits (with a cap) for queued function logs to reach the database.
    pub async fn flush_logs(&self, wait: std::time::Duration) -> bool {
        match self.scenes.log_writer() {
            Some(writer) => writer.flush(wait).await,
            None => true,
        }
    }

    pub fn request_shutdown(&self) {
        let _ = self.cancel.send(true);
    }

    pub(crate) fn cancel_watch(&self) -> watch::Receiver<bool> {
        self.cancel.subscribe()
    }

    pub fn fanout_count(&self, name: &str) -> u64 {
        self.fanout_counts
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(name)
            .copied()
            .unwrap_or(0)
    }

    /// A fanout is running, or one was requested while the previous one was still busy.
    /// Tests wait for this to be false before asserting that a neighbour was not woken:
    /// the result has already been sent (or skipped) for the seen commit.
    pub fn fanout_pending(&self) -> bool {
        let live = self.live.lock().unwrap_or_else(|err| err.into_inner());
        live.draining || live.pending
    }

    /// A table-wide external change of `table` is held back for a later wake (`extwide.rs`).
    /// Tests use it to show that this engine held a commit.
    pub fn wide_held(&self, table: &str) -> bool {
        let live = self.live.lock().unwrap_or_else(|err| err.into_inner());
        live.wide.is_held(table)
    }

    /// An internal mutation (migrations). Not a client call: an `internalMutation` may run here.
    pub async fn internal_mutation(&self, name: &str, args: &Value) -> Result<Value, String> {
        mutate::commit(
            &self.pool,
            &self.isolates,
            &self.scenes,
            &self.registry,
            &self.kick,
            name,
            args,
            None,
            None,
        )
        .await
        .map(|out| out.result)
        .map_err(|err| err.into_message())
    }

    /// Like `internal_mutation`, but writes nothing.
    pub async fn internal_dry_run(&self, name: &str, args: &Value) -> Result<Value, String> {
        mutate::dry_run(
            &self.pool,
            &self.isolates,
            &self.scenes,
            &self.registry,
            name,
            args,
        )
        .await
        .map_err(|err| err.into_message())
    }

    /// Enqueues due cron runs (the worker does this on its own every loop).
    pub async fn tick_crons(&self) -> Result<usize, String> {
        crate::crons::tick(&self.pool).await
    }

    /// For tests: syncs the `crons` table the way a worker does at startup.
    pub async fn sync_crons(&self) -> Result<(), String> {
        let crons = self
            .registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?
            .crons();
        crate::crons::sync(&self.pool, &crons).await
    }

    pub async fn tick_job(&self) -> Result<jobs::JobTick, String> {
        jobs::run_once(
            &self.pool,
            &self.isolates,
            &self.scenes,
            &self.registry,
            &self.kick,
        )
        .await
    }

    pub fn expire_subscriptions(&self) {
        let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
        let expired: Vec<String> = live
            .subs
            .values()
            .filter(|sub| sub.identity.as_ref().is_some_and(Identity::expired))
            .map(|sub| sub.id.clone())
            .collect();
        for id in expired {
            if let Some(sub) = live.subs.remove(&id) {
                let _ = sub.tx.send(
                    serde_json::json!({"type": "error", "id": sub.client_id, "message": "token expired"})
                        .to_string(),
                );
            }
        }
    }

    pub fn unsubscribe(&self, id: &str) {
        self.live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .subs
            .remove(id);
    }

    /// Handle to the scenes registry (for `codegen`).
    pub fn registry_handle(&self) -> Arc<std::sync::Mutex<Registry>> {
        self.registry.clone()
    }

    pub fn registry_snapshot(&self) -> Registry {
        self.registry
            .lock()
            .map(|reg| reg.clone())
            .unwrap_or_default()
    }

    pub fn match_route(&self, method: &str, path: &str) -> crate::registry::RouteMatch {
        self.registry
            .lock()
            .map(|reg| reg.match_route(method, path))
            .unwrap_or(crate::registry::RouteMatch::NotFound)
    }

    /// Runs an `httpAction` already resolved by `match_route`. Does not record steps.
    pub async fn http_action(
        &self,
        name: &str,
        req: &Value,
        identity: Option<&Value>,
        tenant: Option<&str>,
    ) -> Result<Value, CallFail> {
        let key = format!("http:{}", ulid::Ulid::new());
        let meta = crate::logs::Meta { function: name, kind: "httpAction", tenant };
        let run = crate::actions::run(
            &self.pool,
            &self.isolates,
            &self.scenes,
            &self.registry,
            &self.kick,
            name,
            req,
            1,
            &key,
            None,
            identity,
            None,
        );
        crate::logs::capture(self.scenes.log_writer(), meta, |err: &CallFail| crate::logs::FailLine::public(err.message().to_string()), run).await.0
    }

    pub async fn query(
        &self,
        name: &str,
        args: &Value,
        who: &Principal,
    ) -> Result<QueryOut, CallFail> {
        self.query_logged(name, args, who).await.0
    }

    /// `query` plus its `logLines` for the client (also when it fails).
    pub async fn query_logged(
        &self,
        name: &str,
        args: &Value,
        who: &Principal,
    ) -> (Result<QueryOut, CallFail>, Vec<String>) {
        let tenant = who.tenant(args);
        let call = crate::tenants::Call::begin(tenant, crate::tenants::Class::Query);
        if let Err(err) = self.ensure_session(who).await {
            call.end(err.is_engine());
            return (Err(err), Vec::new());
        }
        let meta = crate::logs::Meta { function: name, kind: "query", tenant: Some(tenant) };
        let run = async {
            crate::quota::take(call.usage(), tenant, crate::quota::Rate::Queries, 1.0)?;
            // `query::run` is a client call: an internal function fails as not registered.
            query::run(
                &self.query_pool,
                &self.isolates,
                &self.scenes,
                &self.registry,
                name,
                args,
                who.identity().as_ref().map(|i| &i.value),
            )
            .await
        };
        let (out, lines) = crate::logs::capture(self.scenes.log_writer(), meta, log_fail, run).await;
        call.end(out.as_ref().is_err_and(CallFail::is_engine));
        let lines = crate::logs::client_lines(&lines);
        let out = out.map(|mut out| {
            out.logs = lines.clone();
            out
        });
        (out, lines)
    }

    pub async fn mutation(
        &self,
        name: &str,
        args: &Value,
        who: &Principal,
        key: Option<&str>,
    ) -> Result<MutOut, CallFail> {
        self.mutation_logged(name, args, who, key).await.0
    }

    /// `mutation` plus its `logLines` for the client (also when it fails).
    /// With a key, validation and the shortcut happen before the mutation token is taken: a
    /// replay does not spend it. It still counts as a tenant call.
    pub async fn mutation_logged(
        &self,
        name: &str,
        args: &Value,
        who: &Principal,
        key: Option<&str>,
    ) -> (Result<MutOut, CallFail>, Vec<String>) {
        let tenant = who.tenant(args);
        let call = crate::tenants::Call::begin(tenant, crate::tenants::Class::Mutation);
        if let Err(err) = self.ensure_session(who).await {
            call.end(err.is_engine());
            return (Err(err), Vec::new());
        }
        let prepared = match key {
            Some(key) => match self.prepare_idempotency(name, args, who, key, call.usage()).await {
                Ok(Prepared::Replay(out)) => {
                    call.end(false);
                    crate::metrics::bump(crate::metrics::Counter::MutationReplayed, 1);
                    return (Ok(out), Vec::new());
                }
                Ok(Prepared::Ready(scope)) => Some(scope),
                Err(err) => {
                    call.end(err.is_engine());
                    return (Err(err), Vec::new());
                }
            },
            None => None,
        };
        let meta = crate::logs::Meta { function: name, kind: "mutation", tenant: Some(tenant) };
        let run = async {
            crate::quota::take(call.usage(), tenant, crate::quota::Rate::Mutations, 1.0)?;
            let _inflight = crate::quota::MutationInflight::enter(call.usage());
            // Visibility is checked after the write pass (`commit_client`), against the registry
            // the mutation runs with: a call that waited out a deploy sees the new one.
            mutate::commit_client(
                &self.pool,
                &self.isolates,
                &self.scenes,
                &self.registry,
                &self.kick,
                name,
                args,
                who.identity().as_ref().map(|i| &i.value),
                prepared.as_ref(),
            )
            .await
        };
        let (out, lines) = crate::logs::capture(self.scenes.log_writer(), meta, log_fail, run).await;
        call.end(out.as_ref().is_err_and(CallFail::is_engine));
        let replayed = matches!(&out, Ok(done) if done.replayed);
        if replayed {
            crate::metrics::bump(crate::metrics::Counter::MutationReplayed, 1);
        }
        let lines = crate::logs::client_lines(&lines);
        let out = out.map(|mut out| {
            if out.replayed {
                out.logs.clear();
            } else {
                out.logs = lines.clone();
            }
            out
        });
        (out, if replayed { Vec::new() } else { lines })
    }

    /// A client's call to a public action (`POST /api/action`), run synchronously with its `logLines`
    /// (also when it fails). Order, as for a mutation: session, the action's rate, then visibility,
    /// arguments and `access` declared (`actions::ensure_action`), then the gate, then the handler.
    ///
    /// The gate runs on its own before the handler, with the caller's identity (`query::gate_check`):
    /// an action has no database, and this is the same `members` read a query's gate does. It spends
    /// a query token, like a replay's gate. The handler then runs as its caller and nothing is
    /// stored: no owner, so no journal and no retries. `returns` is checked where the action runs
    /// (`actions::dispatch`). The key only names the `Idempotency-Key` a strict `fetch` sends.
    pub async fn action_logged(
        &self,
        name: &str,
        args: &Value,
        who: &Principal,
    ) -> (Result<Value, CallFail>, Vec<String>) {
        let tenant = who.tenant(args);
        let call = crate::tenants::Call::begin(tenant, crate::tenants::Class::Action);
        if let Err(err) = self.ensure_session(who).await {
            call.end(err.is_engine());
            return (Err(err), Vec::new());
        }
        let meta = crate::logs::Meta { function: name, kind: "action", tenant: Some(tenant) };
        let identity = who.identity();
        let identity = identity.as_ref().map(|i| &i.value);
        let run = async {
            crate::quota::take(call.usage(), tenant, crate::quota::Rate::Actions, 1.0)?;
            // The registry entry is read once: the access check, the gate and the run all use it.
            let func = crate::actions::ensure_action(&self.registry, name, args)?;
            // Held until the action ends; a full engine or tenant answers `server busy` at once.
            let _slot = self.client_actions.enter(tenant, func.tier)?;
            if func.access.as_ref().is_some_and(crate::access::Access::has_gate_rule) {
                crate::quota::take(call.usage(), tenant, crate::quota::Rate::Queries, 1.0)?;
                query::gate_check_func(
                    &self.query_pool,
                    &self.isolates,
                    &self.scenes,
                    &self.registry,
                    &func,
                    name,
                    args,
                    identity,
                )
                .await?;
            }
            let key = format!("action:{}", ulid::Ulid::new());
            crate::actions::dispatch_func(
                Some(&func),
                &self.pool,
                &self.query_pool,
                &self.isolates,
                &self.scenes,
                &self.registry,
                &self.kick,
                name,
                args,
                1,
                &key,
                None,
                identity,
                Some(&self.client_actions),
            )
            .await
        };
        let (out, lines) = crate::logs::capture(self.scenes.log_writer(), meta, log_fail, run).await;
        call.end(out.as_ref().is_err_and(CallFail::is_engine));
        (out, crate::logs::client_lines(&lines))
    }

    /// Visibility and the args first (`ensure_mutation` for a client), so a client cannot probe an
    /// internal function. A miss checks them again after the write pass (`commit_client`).
    /// Hit: replay, after checking access against the current data and identity (below).
    /// Miss: the key goes into the mutation's transaction.
    async fn prepare_idempotency(
        &self,
        name: &str,
        args: &Value,
        who: &Principal,
        key: &str,
        usage: &Arc<crate::tenants::Usage>,
    ) -> Result<Prepared, CallFail> {
        mutate::ensure_mutation(&self.registry, name, args, true)?;
        let scope = crate::idempotency::KeyScope {
            tenant: who.tenant(args).to_string(),
            principal: who.key_owner().map_err(CallFail::caller)?,
            key: key.to_string(),
            func: name.to_string(),
            args_hash: crate::idempotency::args_hash(args),
            legacy_hash: crate::idempotency::legacy_args_hash(args),
        };
        if let Some(stored) = crate::idempotency::lookup(self.pool(), &scope).await? {
            // A replay does not bypass the gate: a caller who no longer has access does not get the
            // stored result. The key row stays; if access is restored within the TTL, the replay works.
            // `Public` and a function without `access` (only in `warn`) keep the usual replay.
            let access = self
                .registry
                .lock()
                .map_err(|_| CallFail::internal("registry lock poisoned"))?
                .get(name)
                .and_then(|func| func.access.clone());
            match access {
                // Its rule lives in the handler and the replay does not run it: there is nothing to check with.
                Some(crate::access::Access::Custom(_)) => {
                    crate::metrics::bump(crate::metrics::Counter::MutationReplayDeniedCustom, 1);
                    return Err(CallFail::caller(crate::access::REPLAY_CUSTOM));
                }
                Some(access) if access.has_gate_rule() => {
                    // Costs an isolate and a read, like a query: it spends its token.
                    crate::quota::take(usage, who.tenant(args), crate::quota::Rate::Queries, 1.0)?;
                    let identity = who.identity();
                    if let Err(err) = query::gate_check(
                        &self.query_pool,
                        &self.isolates,
                        &self.scenes,
                        &self.registry,
                        name,
                        args,
                        identity.as_ref().map(|i| &i.value),
                    )
                    .await
                    {
                        if matches!(err, CallFail::Caller(_)) {
                            crate::metrics::bump(crate::metrics::Counter::MutationReplayDeniedGate, 1);
                        }
                        return Err(err);
                    }
                }
                _ => {}
            }
            let commit = crate::idempotency::resolve_commit(
                self.pool(),
                &self.kick,
                stored.commit_num,
                stored.commit_id,
            )
            .await
            .map_err(CallFail::internal)?;
            return Ok(Prepared::Replay(MutOut {
                commit,
                result: stored.result,
                logs: Vec::new(),
                replayed: true,
            }));
        }
        Ok(Prepared::Ready(scope))
    }

    /// Subscription order: snapshot, registration, then any commits that landed in between.
    pub async fn subscribe(
        self: &Arc<Self>,
        id: String,
        client_id: String,
        name: String,
        args: Value,
        who: &Principal,
        tx: Outbound,
    ) -> Result<(), CallFail> {
        let tenant = who.tenant(&args).to_string();
        // Resubscribing with the same id replaces the previous one (if this one fails, the WebSocket
        // removes it too). If it is the same tenant, it keeps its slot under the cap: that way it
        // doesn't take two, and no other client grabs it in between.
        let old = self
            .live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .subs
            .remove(&id);
        let mut reused = old.and_then(|sub| (sub.tenant == tenant).then_some(sub._slot).flatten());
        let call = crate::tenants::Call::begin(&tenant, crate::tenants::Class::Subscribe);
        if let Err(err) = self.ensure_session(who).await {
            call.end(err.is_engine());
            return Err(err);
        }
        // Tests: the revocation lands here, after the read and before the snapshot.
        #[cfg(debug_assertions)]
        if let Principal::User(identity) = who
            && self.auth.is_native_user(identity)
        {
            self.session_gap.wait().await;
        }
        let identity = who.identity();
        // Before running: if `process.env` changes meanwhile, the old generation marks it dirty.
        let env_gen = self.scenes.generation();
        let mut slot = None;
        let meta = crate::logs::Meta { function: &name, kind: "query", tenant: Some(&tenant) };
        let first = async {
            slot = Some(match reused.take() {
                Some(slot) => slot,
                None => crate::quota::subscription_slot(call.usage(), &tenant)?,
            });
            crate::quota::take(call.usage(), &tenant, crate::quota::Rate::Queries, 1.0)?;
            query::run(
                &self.query_pool,
                &self.isolates,
                &self.scenes,
                &self.registry,
                &name,
                &args,
                identity.as_ref().map(|i| &i.value),
            )
            .await
        };
        let first = crate::logs::capture(self.scenes.log_writer(), meta, log_fail, first).await.0;
        call.end(first.as_ref().is_err_and(CallFail::is_engine));
        let out = first?;
        // The read above predates the snapshot. If the session was closed in between
        // and that commit is already visible, storing it with `visto = c0` would skip it.
        self.ensure_session(who).await?;
        let c0 = out.commit;
        send_result(&tx, &client_id, &out);
        let reads = self.with_session_read(identity.as_ref(), out.reads);
        // If `process.env` changed while it ran, the fanout for that change may have happened before
        // the subscription entered the map: it goes in dirty and another fanout is requested.
        let stale = self.scenes.generation() != env_gen;
        {
            let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            live.subs.insert(
                id.clone(),
                Sub {
                    id: id.clone(),
                    client_id: client_id.clone(),
                    fn_name: name,
                    args,
                    identity,
                    reads,
                    visto: c0,
                    dirty: stale,
                    dirty_since: None,
                    shared: !out.identity_used,
                    tenant,
                    env_gen,
                    tx,
                    _slot: slot,
                },
            );
        }
        if stale {
            self.schedule_drain();
        }
        self.catch_up(&id, c0).await.map_err(CallFail::caller)
    }

    pub fn schedule_drain(self: &Arc<Self>) {
        {
            let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            if live.draining {
                live.pending = true;
                return;
            }
            live.draining = true;
        }
        let engine = Arc::clone(self);
        tokio::spawn(crate::cpu::track(crate::cpu::Area::TaskDrain, async move {
            engine.drain_loop().await;
        }));
    }

    /// Wakes the drain for a scope's held table-wide change once its time is up (`extwide.rs`).
    fn arm_wide(self: &Arc<Self>, scope: String, wait: std::time::Duration) {
        let engine = Arc::clone(self);
        let mut stop = engine.cancel.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stop.wait_for(|stopped| *stopped) => return,
            }
            engine
                .live
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .wide
                .fire(std::time::Instant::now(), &scope);
            engine.schedule_drain();
        });
    }

    async fn drain_loop(self: Arc<Self>) {
        loop {
            if *self.cancel.borrow() {
                let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
                live.draining = false;
                live.pending = false;
                break;
            }
            if let Err(err) = self.drain_once().await {
                eprintln!("fanout: {}", crate::envvars::logged(&err.to_string()));
            }
            let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            if live.pending && !*self.cancel.borrow() {
                live.pending = false;
                continue;
            }
            live.draining = false;
            break;
        }
    }

    async fn drain_once(self: &Arc<Self>) -> Result<(), String> {
        let started = std::time::Instant::now();
        let out = self.drain_inner().await;
        crate::metrics::DRAIN.since(started);
        crate::metrics::bump(crate::metrics::Counter::Drains, 1);
        out
    }

    async fn drain_inner(self: &Arc<Self>) -> Result<(), String> {
        let ultimo = self
            .live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .ultimo_visto;
        let rows: Vec<(i64, Value, String)> = sqlx::query_as(
            "SELECT num, changed, origin FROM commits WHERE num > $1 ORDER BY num",
        )
        .bind(ultimo)
        .fetch_all(&self.fanout_pool)
        .await
        .map_err(|err| err.to_string())?;

        // One batch: every commit since the last seen one, indexed by table only once.
        let mut parsed: Vec<crate::extwide::Row> = Vec::with_capacity(rows.len());
        let mut last = None;
        {
            let _cpu = crate::cpu::Scope::new(crate::cpu::Area::DrainParse);
            for (num, changed, origin) in rows {
                last = Some(num);
                if let Ok(changes) = db::changes_from(&changed) {
                    parsed.push((num, origin, changes));
                }
            }
        }
        crate::metrics::bump(crate::metrics::Counter::DrainCommits, parsed.len() as u64);
        let (groups, timers) = {
            let _cpu = crate::cpu::Scope::new(crate::cpu::Area::DrainMatch);
            let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            // Table-wide external changes that come too soon after the last one are held for a
            // later wake. The ones that came due since the last drain join this batch with their
            // own numbers, so a subscriber that has re-run past them is left alone.
            let split = live.wide.split(std::time::Instant::now(), parsed);
            crate::metrics::bump(crate::metrics::Counter::ExtCommits, split.external);
            crate::metrics::bump(crate::metrics::Counter::ExtWideCommits, split.wide);
            crate::metrics::bump(crate::metrics::Counter::ExtWideDelayed, split.delayed);
            let batch = split.now;
            // Inside the block: the index memoizes keys and does not cross an await.
            let index = anno::ChangeIndex::new(&batch);
            let env_gen = self.scenes.generation();
            for sub in live.subs.values_mut() {
                if !sub.dirty && sub.env_gen != env_gen {
                    // A different `process.env` version: the result may differ. With no commit
                    // touching it, there is no commit number to mark as pending delivery.
                    sub.dirty = true;
                }
                if !sub.dirty
                    && let Some(num) = index.first_touch(&sub.reads, sub.visto)
                {
                    sub.dirty = true;
                    sub.dirty_since = Some(sub.dirty_since.map_or(num, |prev| prev.min(num)));
                }
            }
            if let Some(num) = last {
                live.ultimo_visto = num;
            }
            let mut groups: HashMap<String, Vec<String>> = HashMap::new();
            for sub in live.subs.values() {
                if sub.dirty {
                    let key = group_key(sub);
                    groups.entry(key).or_default().push(sub.id.clone());
                }
            }
            (groups, split.timers)
        };
        for (scope, wait) in timers {
            self.arm_wide(scope, wait);
        }

        // Groups re-run concurrently, with a cap: each one holds an isolate and a connection.
        // Groups are independent of each other and only one fanout runs at a time, so a
        // subscription never runs twice in parallel within the fanout.
        // A low cap and dedicated connections (`fanout_pool`): the fanout never takes connections
        // from the mutation and query pool, and with few groups at a time it doesn't starve their CPU.
        let limit = self.fanout_limit;
        let gate = Arc::new(tokio::sync::Semaphore::new(limit));
        let mut set = tokio::task::JoinSet::new();
        for ids in groups.into_values() {
            let engine = Arc::clone(self);
            let gate = Arc::clone(&gate);
            crate::metrics::bump(crate::metrics::Counter::DrainGroups, 1);
            set.spawn(crate::cpu::track(
                crate::cpu::Area::TaskGroup,
                crate::metrics::scope(crate::metrics::Path::Fanout, async move {
                    let _permit = gate.acquire_owned().await;
                    engine.execute_group(ids, true).await
                }),
            ));
        }
        let mut first_err = None;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(err)) => first_err = first_err.or(Some(err)),
                Err(err) => first_err = first_err.or(Some(err.to_string())),
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    async fn catch_up(self: &Arc<Self>, id: &str, c0: i64) -> Result<(), String> {
        let rows: Vec<(i64, Value)> =
            sqlx::query_as("SELECT num, changed FROM commits WHERE num > $1 ORDER BY num")
                .bind(c0)
                .fetch_all(&self.query_pool)
                .await
                .map_err(|err| err.to_string())?;
        if rows.is_empty() {
            return Ok(());
        }
        let overlaps_any = {
            let live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            let Some(sub) = live.subs.get(id) else {
                return Ok(());
            };
            rows.iter()
                .any(|(_, changed)| match db::changes_from(changed) {
                    Ok(changes) => anno::overlaps(&sub.reads, &changes),
                    Err(()) => true,
                })
        };
        if !overlaps_any {
            return Ok(());
        }
        let ultimo = self
            .live
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .ultimo_visto;
        let already_passed = rows.iter().any(|(num, _)| *num <= ultimo);
        if already_passed {
            self.execute_group(vec![id.to_string()], false).await?;
        }
        self.schedule_drain();
        Ok(())
    }

    async fn execute_group(self: &Arc<Self>, ids: Vec<String>, count: bool) -> Result<(), String> {
        let (name, args, identity, key, rep, shared, tenant) = {
            let live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            let Some(sub) = ids.iter().find_map(|id| live.subs.get(id)) else {
                return Ok(());
            };
            (
                sub.fn_name.clone(),
                sub.args.clone(),
                sub.identity.clone(),
                group_key(sub),
                sub.id.clone(),
                ids.len() > 1 && sub.shared,
                sub.tenant.clone(),
            )
        };
        if identity.as_ref().is_some_and(Identity::expired) {
            // The token expired: don't run again on behalf of that user.
            let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            for id in ids {
                let same = live.subs.get(&id).is_some_and(|sub| group_key(sub) == key);
                if same && let Some(sub) = live.subs.remove(&id) {
                    let _ = sub.tx.send(
                        serde_json::json!({"type": "error", "id": sub.client_id, "message": "token expired"})
                            .to_string(),
                    );
                }
            }
            return Ok(());
        }
        // `count` means the fanout: it uses its own pool. Bringing a new subscription up to date does not.
        let pool = if count {
            &self.fanout_pool
        } else {
            &self.query_pool
        };
        if self.end_if_session_closed(pool, identity.as_ref(), &ids, &key).await? {
            return Ok(());
        }
        // Tests: the revocation lands here, after the read and before the snapshot.
        #[cfg(debug_assertions)]
        if identity.as_ref().is_some_and(|id| self.auth.is_native_user(id)) {
            self.session_gap.wait().await;
        }
        // A shared group (several users, the query did not read ctx.auth) runs without a caller and
        // with its own warm scene: neither the identity nor the scene state of any
        // subscriber (or its tenant) ends up in a result that everyone receives.
        let started = std::time::Instant::now();
        let env_gen = self.scenes.generation();
        let meta = crate::logs::Meta { function: &name, kind: "query", tenant: Some(&tenant) };
        let run = async { if shared {
            query::run_keyed(
                pool,
                &self.isolates,
                &self.scenes,
                &self.registry,
                &name,
                &args,
                None,
                Some(format!("s:{name}:{}", canonical(&args))),
                true,
            )
            .await
        } else {
            query::run(
                pool,
                &self.isolates,
                &self.scenes,
                &self.registry,
                &name,
                &args,
                identity.as_ref().map(|i| &i.value),
            )
            .await
        } };
        let out = crate::logs::capture(self.scenes.log_writer(), meta, log_fail, run).await.0;
        // The fanout also counts as tenant load (otherwise `tenant_hot_spot` only sees the initial subscribe).
        crate::tenants::add_busy(&tenant, started.elapsed());
        // The read above predates the snapshot. If the session was closed, nothing is
        // delivered and `visto` does not advance: the fanout does not skip the revocation.
        if self.end_if_session_closed(pool, identity.as_ref(), &ids, &key).await? {
            return Ok(());
        }
        // Shared, but this time it read the caller or failed: deliver to nobody (a
        // result without a caller belongs to no one). Each one re-runs with its own identity.
        if shared && out.as_ref().map_or(true, |o| o.identity_used) {
            let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
            for id in &ids {
                if let Some(sub) = live.subs.get_mut(id)
                    && group_key(sub) == key
                {
                    sub.shared = false;
                    sub.dirty = true;
                }
            }
            drop(live);
            crate::metrics::bump(crate::metrics::Counter::FanoutSplit, 1);
            self.schedule_drain();
            return Ok(());
        }
        match out {
            Ok(out) => {
                if count {
                    let mut counts = self
                        .fanout_counts
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    *counts.entry(name.clone()).or_default() += 1;
                }
                let mut delivered = Vec::new();
                let stale = self.scenes.generation() != env_gen;
                let mut redo = false;
                let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
                if count {
                    crate::metrics::bump(crate::metrics::Counter::FanoutReruns, 1);
                }
                for id in ids {
                    let Some(sub) = live.subs.get_mut(&id) else {
                        continue;
                    };
                    if group_key(sub) != key {
                        continue;
                    }
                    // Another run already delivered with a newer `process.env`: this result
                    // (e.g. from `catch_up`, outside the fanout) is late and is not sent.
                    if sub.env_gen > env_gen {
                        continue;
                    }
                    // It ran with the `process.env` from before a change: don't send; re-run it.
                    if stale {
                        sub.dirty = true;
                        redo = true;
                        continue;
                    }
                    sub.shared = !out.identity_used;
                    if shared && sub.id != rep {
                        crate::metrics::bump(crate::metrics::Counter::FanoutShared, 1);
                    }
                    sub.reads = self.with_session_read(sub.identity.as_ref(), out.reads.clone());
                    sub.visto = out.commit;
                    sub.dirty = false;
                    sub.env_gen = env_gen;
                    let _cpu = crate::cpu::Scope::new(crate::cpu::Area::FanoutSend);
                    send_result(&sub.tx, &sub.client_id, &out);
                    if let Some(num) = sub.dirty_since
                        && num <= out.commit
                    {
                        delivered.push(num);
                        sub.dirty_since = None;
                    }
                }
                drop(live);
                // Outside the `live` lock: the commit-time map has its own.
                delivered.into_iter().for_each(crate::metrics::delivered);
                if redo {
                    self.schedule_drain();
                }
            }
            Err(err) => {
                let message = err.public_message(&name);
                let stale = self.scenes.generation() != env_gen;
                let mut redo = false;
                let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
                let ultimo = live.ultimo_visto;
                for id in ids {
                    let Some(sub) = live.subs.get_mut(&id) else {
                        continue;
                    };
                    if group_key(sub) != key || sub.env_gen > env_gen {
                        continue;
                    }
                    // The error may have come from the old `process.env`: re-run before sending it.
                    if stale {
                        sub.dirty = true;
                        redo = true;
                        continue;
                    }
                    sub.dirty = false;
                    sub.dirty_since = None;
                    sub.env_gen = env_gen;
                    if sub.visto < ultimo {
                        sub.visto = ultimo;
                    }
                    let _ = sub.tx.send(
                        serde_json::json!({
                            "type": "error",
                            "id": sub.client_id,
                            "message": message,
                        })
                        .to_string(),
                    );
                }
                drop(live);
                if redo {
                    self.schedule_drain();
                }
            }
        }
        Ok(())
    }

    /// Closed native session: drops the group with `NOT_LOGGED_IN` and delivers nothing.
    /// `Ok(true)` if it was dropped. A provider identity is not checked. A database error delivers nothing.
    async fn end_if_session_closed(
        &self,
        pool: &PgPool,
        identity: Option<&Identity>,
        ids: &[String],
        key: &str,
    ) -> Result<bool, String> {
        let Some(identity) = identity else {
            return Ok(false);
        };
        if !self.auth.is_native_user(identity) {
            return Ok(false);
        }
        let sid = identity.sid.as_deref().unwrap_or("");
        let user = crate::auth_http::subject(identity).unwrap_or("");
        match crate::auth_session::session_live(pool, sid, user).await {
            Ok(crate::auth_session::Live::Open) => Ok(false),
            Ok(crate::auth_session::Live::Closed) => {
                let mut live = self.live.lock().unwrap_or_else(|err| err.into_inner());
                for id in ids {
                    let same = live.subs.get(id).is_some_and(|sub| group_key(sub) == key);
                    if same && let Some(sub) = live.subs.remove(id) {
                        let _ = sub.tx.send(
                            serde_json::json!({"type": "error", "id": sub.client_id, "message": "NOT_LOGGED_IN"})
                                .to_string(),
                        );
                    }
                }
                Ok(true)
            }
            Err(_) => {
                eprintln!("vitral: auth session: database error");
                Err("auth session: database error".into())
            }
        }
    }

    /// Native access: the session must still be alive and belong to the identity. A provider
    /// identity has no such read.
    async fn ensure_session(&self, who: &Principal) -> Result<(), CallFail> {
        let Principal::User(identity) = who else {
            return Ok(());
        };
        if !self.auth.is_native_user(identity) {
            return Ok(());
        }
        let Some(sid) = identity.sid.as_deref() else {
            return Err(CallFail::NotLoggedIn);
        };
        let user = crate::auth_http::subject(identity).unwrap_or("");
        match crate::auth_session::session_seen(self.pool(), sid, user).await {
            Ok(crate::auth_session::Live::Open) => Ok(()),
            Ok(crate::auth_session::Live::Closed) => Err(CallFail::NotLoggedIn),
            Err(_) => {
                eprintln!("vitral: auth session: database error");
                Err(CallFail::internal("internal error"))
            }
        }
    }

    /// A native user's subscription records its session row, in addition to what the query read.
    fn with_session_read(&self, identity: Option<&Identity>, mut reads: Vec<Read>) -> Vec<Read> {
        let Some(identity) = identity else {
            return reads;
        };
        if !self.auth.is_native_user(identity) {
            return reads;
        }
        let Some(sid) = identity.sid.clone() else {
            return reads;
        };
        if !reads
            .iter()
            .any(|read| matches!(read, Read::Session { sid: existing } if existing == &sid))
        {
            reads.push(Read::Session { sid });
        }
        reads
    }

    pub async fn refresh_auth_token(
        &self,
        presented: &str,
    ) -> Result<crate::auth_session::Refreshed, crate::auth_session::SessionErr> {
        crate::auth_session::refresh(self.pool(), &self.auth, &self.kick, presented).await
    }

    pub async fn list_user_sessions(
        &self,
        user_id: &str,
    ) -> Result<Vec<crate::auth_session::SessionInfo>, crate::auth_session::SessionErr> {
        crate::auth_session::list_user_sessions(self.pool(), user_id).await
    }

    pub async fn revoke_user_session(
        &self,
        user_id: &str,
        sid: &str,
    ) -> Result<(), crate::auth_session::SessionErr> {
        crate::auth_session::revoke_owned(self.pool(), &self.kick, user_id, sid).await
    }

    /// Closes the user's other sessions and keeps `sid`. Returns how many changed. Once it has
    /// committed it does not fail: if numbering is late, the fan-out catches up.
    pub async fn revoke_other_sessions(
        &self,
        user_id: &str,
        sid: &str,
    ) -> Result<usize, crate::auth_session::SessionErr> {
        use crate::auth_session::SessionErr;
        let mut tx = self.pool().begin().await.map_err(|_| SessionErr::Internal)?;
        let commits = crate::auth_session::revoke_others_from(&mut tx, user_id, sid).await?;
        tx.commit().await.map_err(|_| SessionErr::Internal)?;
        if self.settle_commits(&commits).await.is_err() {
            eprintln!("vitral: auth session: the revocation was committed and the fan-out will catch up");
        }
        Ok(commits.len())
    }

    /// Revokes a session from `/admin/auth/*`. `meta` is the `admin_action` (with the actor).
    pub(crate) async fn admin_revoke_session(
        &self,
        sid: &str,
        meta: &Value,
    ) -> Result<bool, crate::auth_session::SessionErr> {
        crate::auth_session::revoke_by_admin(self.pool(), &self.kick, sid, meta).await
    }

    /// Revokes every open session of the user and records an `admin_action` with `count`.
    /// `meta` carries the actor and the action. Returns how many changed.
    pub(crate) async fn admin_revoke_all(
        &self,
        user_id: &str,
        meta: &Value,
    ) -> Result<usize, crate::auth_session::SessionErr> {
        use crate::auth_session::SessionErr;
        let mut tx = self.pool().begin().await.map_err(|_| SessionErr::Internal)?;
        let commits = crate::auth_session::revoke_all_for_admin(&mut tx, user_id).await?;
        let meta = with_count(meta, commits.len());
        crate::auth_audit::append(&mut *tx, crate::auth_audit::Event::AdminAction, Some(user_id), None, &meta)
            .await
            .map_err(|_| SessionErr::Internal)?;
        tx.commit().await.map_err(|_| SessionErr::Internal)?;
        self.settle_after_admin_commit(&commits, "sessions_revoke_all").await;
        Ok(commits.len())
    }

    /// Disables the user and revokes their sessions in one transaction. Disabling twice
    /// keeps the first `disabled_at`. Session creation rereads `disabled_at` under the same
    /// per-user lock that `revoke_all_for_admin` takes: an in-flight sign-in either does not
    /// insert, or inserts first and this transaction revokes its session.
    pub(crate) async fn admin_disable_user(
        &self,
        user_id: &str,
        meta: &Value,
    ) -> Result<(chrono::DateTime<chrono::Utc>, usize), crate::auth_session::SessionErr> {
        use crate::auth_session::SessionErr;
        let mut tx = self.pool().begin().await.map_err(|_| SessionErr::Internal)?;
        // Idempotent upsert of a flag row that returns its value. Not a silent `DO NOTHING`:
        // the second disable keeps the first one's timestamp and reports it.
        let disabled_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now()) \
             ON CONFLICT (user_id) DO UPDATE SET disabled_at = coalesce(auth_users.disabled_at, now()) \
             RETURNING disabled_at",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| SessionErr::Internal)?;
        let commits = crate::auth_session::revoke_all_for_admin(&mut tx, user_id).await?;
        let meta = with_count(meta, commits.len());
        crate::auth_audit::append(&mut *tx, crate::auth_audit::Event::AdminAction, Some(user_id), None, &meta)
            .await
            .map_err(|_| SessionErr::Internal)?;
        tx.commit().await.map_err(|_| SessionErr::Internal)?;
        self.settle_after_admin_commit(&commits, "user_disable").await;
        Ok((disabled_at, commits.len()))
    }

    /// For a compromised signing key: a new key, the old ones deleted with no overlap, and every
    /// session of every user revoked, in one transaction. `actor` goes to the audit.
    pub(crate) async fn admin_emergency_rotate(
        &self,
        actor: &serde_json::Map<String, Value>,
    ) -> Result<crate::auth::EmergencyRotation, String> {
        let action = "keys_emergency_rotate";
        let (done, commits) = self.auth.emergency_rotate(actor, action).await?;
        self.settle_after_admin_commit(&commits, action).await;
        Ok(done)
    }

    /// Numbers the commits of an admin action that has already committed. If that fails, the change
    /// is already in the database and `sequence_soon` will pick it up: a warning is logged (only the
    /// action, no ids or emails) and the route still responds 200.
    async fn settle_after_admin_commit(&self, commits: &[i64], action: &str) {
        let forced = self
            .admin_settle_fail
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        let settled = if forced {
            self.kick.sequence_soon();
            Err(())
        } else {
            self.settle_commits(commits).await
        };
        if settled.is_err() {
            eprintln!("vitral: auth admin: {action}: committed; numbering continues in the background");
        }
    }
}

/// `meta` with `count`. A `meta` that is not an object becomes `{count}`.
fn with_count(meta: &Value, count: usize) -> Value {
    let mut out = meta.as_object().cloned().unwrap_or_default();
    out.insert("count".into(), Value::from(count));
    Value::Object(out)
}

/// Same function, same arguments and same identity share a run. Two users never do.
/// With a `sid`, neither do two sessions of the same user: lifetime is per session.
fn group_key(sub: &Sub) -> String {
    let sid = sub
        .identity
        .as_ref()
        .and_then(|identity| identity.sid.as_deref())
        .unwrap_or("");
    // Without `ctx.auth` the result does not depend on the caller. An expired session is never shared:
    // it falls into its own group and is closed. Without a `sid` the key is the previous format (a provider).
    if sub.shared && !sub.identity.as_ref().is_some_and(Identity::expired) {
        if sid.is_empty() {
            return format!("{}\n{}\nshared", sub.fn_name, canonical(&sub.args));
        }
        return format!("{}\n{}\nshared\n{sid}", sub.fn_name, canonical(&sub.args));
    }
    // `exp` is part of the key: each session expires on its own.
    let who = sub
        .identity
        .as_ref()
        .map(|i| format!("{}@{}", canonical(&i.value), i.exp))
        .unwrap_or_else(|| "null".into());
    if sid.is_empty() {
        format!("{}\n{}\n{}", sub.fn_name, canonical(&sub.args), who)
    } else {
        format!("{}\n{}\n{}\n{sid}", sub.fn_name, canonical(&sub.args), who)
    }
}

fn send_result(tx: &Outbound, id: &str, out: &QueryOut) {
    let _ = tx.send(
        serde_json::json!({
            "type": "result",
            "id": id,
            "commit": out.commit,
            "result": out.result,
        })
        .to_string(),
    );
}

/// JSON with every object's keys sorted. `serde_json` keeps insertion order
/// (`preserve_order`), so anything that compares args as text goes through here.
pub(crate) fn canonical(value: &Value) -> String {
    serde_json::to_string(&canonicalize(value)).unwrap_or_else(|_| "null".into())
}

fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), canonicalize(&map[key]));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Makes the next scene registration wait `ms` on the host after the isolate starts:
/// the scene is already running and the watchdog clock is ticking. Only tests use it; at 0, it changes nothing.
static REGISTER_HOST_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[doc(hidden)]
pub fn test_delay_next_register(ms: u64) {
    REGISTER_HOST_DELAY_MS.store(ms, std::sync::atomic::Ordering::SeqCst);
}

/// Evaluates `scenes` (the JS of `units`) into `registry` and runs the checks that boot and deploy
/// share: the component rules (`components.rs`; the manifest ones before any code runs, the hook
/// bindings after the namespace rules), public functions without `access` (a warning in `warn`, an error in `enforce`) and the cron
/// declarations. Returns the crons. Touches no index, cron row or worker.
async fn load_checked(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    units: &crate::deploy::Units,
    registry: &Arc<Mutex<Registry>>,
    access: crate::access::Mode,
) -> Result<Vec<crate::crons::CronDecl>, crate::deploy::DeployError> {
    use crate::deploy::DeployError;
    let components = units.components();
    crate::components::check_manifests(&components, &scenes.env()).map_err(DeployError::Component)?;
    register_scenes(pool, isolates, scenes, registry)
        .await
        .map_err(DeployError::Invalid)?;
    register_node(units, registry).map_err(DeployError::Invalid)?;
    let reg = registry
        .lock()
        .map_err(|_| DeployError::Invalid("registry lock poisoned".into()))?
        .clone();
    crate::components::check_registry(&components, &reg).map_err(DeployError::Component)?;
    crate::components::check_hooks(&units.installed(), &reg).map_err(DeployError::Component)?;
    let report = crate::access::report(&reg);
    crate::access::apply(&report, access).map_err(DeployError::Invalid)?;
    validate_crons(&reg).map_err(DeployError::Invalid)
}

/// Registers what the app unit's `"use node"` module exports as actions of the Node tier, after
/// the scenes (so a name a scene already uses is a clash, not an overwrite). They go through the
/// same declaration checks as a strict `action(...)`. Needs no Node: the exports were read at
/// deploy and are stored with the unit.
fn register_node(units: &crate::deploy::Units, registry: &Arc<Mutex<Registry>>) -> Result<(), String> {
    use crate::registry::Tier;
    let Some(node) = units.node() else {
        return Ok(());
    };
    let poisoned = || "registry lock poisoned".to_string();
    registry.lock().map_err(|_| poisoned())?.set_unit(crate::deploy::APP_UNIT.to_string());
    for action in &node.actions {
        let name = &action.name;
        if registry.lock().map_err(|_| poisoned())?.get(name).is_some() {
            return Err(format!("the node action {name} has the name of another function"));
        }
        // `custom` is allowed, as for a strict action: the handler checks the caller with `ctx.auth`
        // (and `ctx.runQuery` for anything that needs a read, such as a membership).
        db::register_in(registry, "action", name.clone(), &action.args, action.returns.as_ref(), action.access.as_ref(), false)
            .map_err(|err| format!("the node action {name}: {err}"))?;
        registry.lock().map_err(|_| poisoned())?.set_tier(name, Tier::Node);
    }
    Ok(())
}

/// Crons are always validated: each one calls a registered mutation or action, with valid args.
fn validate_crons(reg: &Registry) -> Result<Vec<crate::crons::CronDecl>, String> {
    let crons = reg.crons();
    for decl in &crons {
        match reg.get(&decl.func) {
            Some(f) if f.http => {
                return Err(format!(
                    "cron {}: {} is an httpAction; a cron calls a mutation or action",
                    decl.name, decl.func
                ));
            }
            Some(f)
                if matches!(
                    f.kind,
                    crate::registry::Kind::Mutation | crate::registry::Kind::Action
                ) =>
            {
                crate::registry::validate_args(&f.args, &decl.args)
                    .map_err(|err| format!("cron {}: {err}", decl.name))?;
            }
            Some(_) => {
                return Err(format!(
                    "cron {}: {} is neither a mutation nor an action",
                    decl.name, decl.func
                ));
            }
            None => {
                return Err(format!(
                    "cron {}: function not registered: {}",
                    decl.name, decl.func
                ));
            }
        }
    }
    Ok(crons)
}

pub(crate) async fn register_scenes(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<Mutex<Registry>>,
) -> Result<(), String> {
    let source = script::build(
        scenes,
        false,
        "",
        &Value::Object(Map::new()),
        "query",
        0,
        None,
    );
    // Isolate before connection, as everywhere else (see `exec::drive_running`).
    let running = crate::isolate::start_in(isolates, source, crate::limits::REGISTER_LIMIT)
        .await
        .map_err(CallFail::into_message)?;
    // Tests only: the host is slow to handle the first declaration, like a busy runtime.
    let slow = REGISTER_HOST_DELAY_MS.swap(0, std::sync::atomic::Ordering::SeqCst);
    if slow > 0 {
        tokio::time::sleep(Duration::from_millis(slow)).await;
    }
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    let mut session = Session::new(Mode::Register, 0, registry.clone());
    exec::drive_running(running, &mut tx, &mut session)
        .await
        .map_err(|err| format!("registration: {err}"))?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(())
}

fn spawn_listener(engine: Arc<Engine>) {
    tokio::spawn(crate::cpu::track(crate::cpu::Area::TaskListener, async move {
        let mut cancel = engine.cancel.subscribe();
        let mut poll = tokio::time::interval(FANOUT_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut listener: Option<PgListener> = None;
        // The LISTEN uses its own connection, outside the pool: previously it held one of the
        // DATABASE_POOL_SIZE connections forever.
        let listen_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .connect_lazy_with((*engine.pool.connect_options()).clone());
        loop {
            if *cancel.borrow() {
                break;
            }
            if listener.is_none() {
                match PgListener::connect_with(&listen_pool).await {
                    Ok(mut fresh) => {
                        fresh.ignore_pool_close_event(true);
                        if fresh
                            .listen_all(["live", crate::apikeys::REVOKED_CHANNEL, crate::envvars::CHANNEL])
                            .await
                            .is_ok()
                        {
                            listener = Some(fresh);
                            // While there was no LISTEN, a key may have been revoked without us noticing.
                            engine.bump_key_generation();
                            engine.env_kick.notify_one();
                            engine.schedule_drain();
                        } else {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        }
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                }
            }
            let wake = {
                let Some(current) = listener.as_mut() else {
                    continue;
                };
                tokio::select! {
                    changed = cancel.changed() => {
                        if changed.is_err() || *cancel.borrow() {
                            Wake::Cancel
                        } else {
                            Wake::Kick
                        }
                    }
                    _ = engine.kick.notified() => Wake::Kick,
                    _ = poll.tick() => Wake::Poll,
                    note = current.recv() => match note {
                        Ok(n) if n.channel() == crate::apikeys::REVOKED_CHANNEL => Wake::Revoked,
                        Ok(n) if n.channel() == crate::envvars::CHANNEL => Wake::Env,
                        Ok(_) => Wake::Note(false),
                        Err(_) => Wake::Note(true),
                    },
                }
            };
            match wake {
                Wake::Cancel => break,
                Wake::Note(true) => {
                    listener = None;
                    engine.schedule_drain();
                }
                Wake::Revoked => engine.note_key_revoked(),
                Wake::Env => engine.env_kick.notify_one(),
                Wake::Note(false) | Wake::Kick | Wake::Poll => engine.schedule_drain(),
            }
        }
    }));
}

enum Wake {
    Cancel,
    Revoked,
    Env,
    Kick,
    Poll,
    Note(bool),
}

/// Rereads `process.env` on every notification and, in case one was lost, every 30 s if `env_version` changed.
/// An error (e.g. a different `VITRAL_MASTER_KEY` on this replica) keeps the previous version.
fn spawn_env_watch(engine: Arc<Engine>) {
    let mut cancel = engine.cancel.subscribe();
    tokio::spawn(async move {
        loop {
            let poll = tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        break;
                    }
                    continue;
                }
                _ = engine.env_kick.notified() => false,
                _ = tokio::time::sleep(Duration::from_secs(30)) => true,
            };
            if poll {
                match crate::envvars::version(&engine.pool).await {
                    Ok(v) if v == engine.scenes.env().version => continue,
                    Ok(_) => {}
                    Err(_) => continue,
                }
            }
            if let Err(err) = engine.reload_env().await {
                eprintln!("env: could not reload: {err}");
            }
        }
    });
}

/// An idle subscription expires too: it doesn't wait for a write to wake it.
fn spawn_expiry(engine: Arc<Engine>) {
    let mut cancel = engine.cancel.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(15)) => {
                    engine.expire_subscriptions();
                }
            }
        }
    });
}

fn spawn_sweeper(engine: Arc<Engine>) {
    let mut cancel = engine.cancel.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(3600)) => {
                    let _ = sqlx::query(
                        "DELETE FROM commits WHERE at < now() - interval '24 hours'",
                    )
                    .execute(&engine.pool)
                    .await;
                    if sqlx::query(
                        "DELETE FROM admin_audit WHERE at < now() - interval '90 days'",
                    )
                    .execute(&engine.pool)
                    .await
                    .is_err()
                    {
                        eprintln!("sweep of browser audit log failed");
                    }
                    if let Err(err) = crate::files::sweep(&engine.pool, &engine.file_root).await {
                        eprintln!("sweep of files: {err}");
                    }
                    if let Err(err) = crate::idempotency::expire(&engine.pool).await {
                        eprintln!("sweep of mutation keys: {err}");
                    }
                    if let Err(err) = crate::auth_limits::sweep(&engine.pool).await {
                        eprintln!("sweep of auth limits: {err}");
                    }
                    if let Err(err) = crate::auth_audit::sweep(&engine.pool).await {
                        eprintln!("sweep of auth audit log: {err}");
                    }
                    if let Err(err) = crate::auth_session::sweep(&engine.pool).await {
                        eprintln!("sweep of session devices: {err}");
                    }
                    if let Err(err) = crate::auth_oauth::sweep(&engine.pool).await {
                        eprintln!("sweep of oauth requests: {err}");
                    }
                    if let Err(err) = crate::auth_email::sweep(&engine.pool).await {
                        eprintln!("sweep of auth challenges: {err}");
                    }
                    if let Err(err) = crate::auth_totp::sweep(&engine.pool).await {
                        eprintln!("sweep of totp: {err}");
                    }
                    if let Err(err) = crate::auth_passkey::sweep(&engine.pool).await {
                        eprintln!("sweep of passkeys: {err}");
                    }
                }
            }
        }
    });
}

/// A call's error as a line in its log (`logs::capture`). A tenant limit is not a
/// function failure: it leaves no line.
fn log_fail(err: &CallFail) -> Option<crate::logs::FailLine> {
    match err {
        CallFail::Limited(_) => None,
        // The detail stays in the table; the client gets `public_message` ("internal error").
        err if err.is_engine() => Some(crate::logs::FailLine {
            text: format!("Uncaught Error: {}", err.message()),
            private: true,
        }),
        err => crate::logs::FailLine::public(format!("Uncaught Error: {}", err.message())),
    }
}

/// Pause between "the session is open" and the query. Only with `debug_assertions`
/// (`cargo test` is not a release build). It does not exist in production: the second read, after
/// the snapshot, covers a revocation that already committed, and one that commits later lands
/// above `visto` and is seen by the fanout.
#[cfg(debug_assertions)]
mod session_gap {
    use std::sync::Mutex;

    use tokio::sync::oneshot;

    struct Armed {
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    }

    /// One per engine.
    #[derive(Default)]
    pub struct Gate(Mutex<Option<Armed>>);

    pub struct SessionGap {
        entered: Option<oneshot::Receiver<()>>,
        release: Option<oneshot::Sender<()>>,
    }

    impl SessionGap {
        /// Waits until the next native query has passed the session read.
        pub async fn entered(&mut self) {
            if let Some(entered) = self.entered.take() {
                let _ = entered.await;
            }
        }

        /// Resumes the query. If the test fails first, dropping the guard resumes it too.
        pub fn release(&mut self) {
            self.release.take();
        }
    }

    impl Drop for SessionGap {
        fn drop(&mut self) {
            self.release.take();
        }
    }

    impl Gate {
        pub fn arm(&self) -> SessionGap {
            let (entered_tx, entered_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            {
                let mut guard = self.0.lock().unwrap_or_else(|err| err.into_inner());
                *guard = Some(Armed {
                    entered: entered_tx,
                    release: release_rx,
                });
            }
            SessionGap {
                entered: Some(entered_rx),
                release: Some(release_tx),
            }
        }

        pub async fn wait(&self) {
            let armed = {
                let mut guard = self.0.lock().unwrap_or_else(|err| err.into_inner());
                guard.take()
            };
            if let Some(armed) = armed {
                let _ = armed.entered.send(());
                let _ = armed.release.await;
            }
        }
    }
}

/// What [`Engine::arm_session_gap`] returns.
#[cfg(debug_assertions)]
pub use session_gap::SessionGap;

#[cfg(test)]
mod key_owner_tests {
    use serde_json::json;

    use super::Principal;
    use crate::auth::Identity;

    fn user(value: serde_json::Value) -> Principal {
        Principal::User(Identity { value, exp: u64::MAX / 2, sid: None })
    }

    #[test]
    fn without_token_identifier_does_not_share_empty() {
        let with_token = user(json!({
            "tokenIdentifier": "https://idp.test|ana",
            "issuer": "other",
            "subject": "x",
        }));
        assert_eq!(with_token.key_owner().unwrap(), "https://idp.test|ana");

        let empty = user(json!({
            "tokenIdentifier": "",
            "issuer": "https://idp.test",
            "subject": "ana",
        }));
        let no_claim = user(json!({
            "issuer": "https://idp.test",
            "subject": "ana",
        }));
        assert_eq!(empty.key_owner().unwrap(), "https://idp.test|ana");
        assert_eq!(no_claim.key_owner().unwrap(), empty.key_owner().unwrap());

        let other = user(json!({"issuer": "https://idp.test", "subject": "beto"}));
        assert_ne!(other.key_owner().unwrap(), no_claim.key_owner().unwrap());
        assert_ne!(no_claim.key_owner().unwrap(), "");

        assert_eq!(
            user(json!({})).key_owner().unwrap_err(),
            super::NO_PRINCIPAL
        );
        assert!(user(json!({"subject": "ana"})).key_owner().is_err());
        assert!(
            user(json!({"issuer": "", "subject": "ana", "tokenIdentifier": ""})).key_owner().is_err()
        );
        assert_eq!(Principal::Server(None).key_owner().unwrap(), "server:*");
        assert_eq!(
            Principal::Server(Some("acme".into())).key_owner().unwrap(),
            "server:acme"
        );
    }
}
