use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use crate::auth_config::AuthAdminConfig;
use crate::clock::{self, Clock, ManualClock};
use crate::db;
use crate::node::runtime::NodeRuntime;
use crate::server;
use crate::subscribe::Engine;

pub struct TestServer {
    pub engine: Arc<Engine>,
    pub url: String,
    pub file_root: PathBuf,
    schema: String,
    admin: PgPool,
    serve: JoinHandle<()>,
    /// What the engine started with: `boot_again` and `restart_ext` start with the same.
    config: AuthAdminConfig,
}

impl TestServer {
    /// Always under `enforce`, ignoring `VITRAL_ACCESS`: a test does not depend on the environment
    /// of whoever runs it, and a test scene without `access` does not start. Tests of `warn` use
    /// `start_with`.
    pub async fn start(dir: &Path, worker: bool) -> Result<Self, String> {
        Self::start_with(dir, worker, crate::access::Mode::Enforce).await
    }

    pub async fn start_with(dir: &Path, worker: bool, access: crate::access::Mode) -> Result<Self, String> {
        Self::start_with_source(dir, worker, access, crate::deploy::ScenesSource::Dir).await
    }

    /// Push mode (`VITRAL_SCENES_SOURCE=push`) in `enforce`: the scenes come from
    /// `POST /admin/deploy`, not from `dir`. `dir` still holds `auth.config.json` and
    /// `limits.json`, if any; it may be empty.
    pub async fn start_push(dir: &Path, worker: bool) -> Result<Self, String> {
        Self::start_with_source(dir, worker, crate::access::Mode::Enforce, crate::deploy::ScenesSource::Push)
            .await
    }

    /// `start_with` with the scenes source as a parameter (never from the environment).
    pub async fn start_with_source(
        dir: &Path,
        worker: bool,
        access: crate::access::Mode,
        source: crate::deploy::ScenesSource,
    ) -> Result<Self, String> {
        Self::start_inner(
            dir,
            worker,
            access,
            source,
            None,
            NodeRuntime::off(),
            clock::system(),
            None,
            None,
        )
        .await
    }

    /// Push mode with the Node tier configured (never read from the environment).
    pub async fn start_node(dir: &Path, worker: bool, node: NodeRuntime) -> Result<Self, String> {
        Self::start_inner(
            dir,
            worker,
            crate::access::Mode::Enforce,
            crate::deploy::ScenesSource::Push,
            None,
            node,
            clock::system(),
            None,
            None,
        )
        .await
    }

    /// Starts with the external-writes capture configured (never read from the environment). The
    /// engine's sessions carry the marker `application_name` the triggers skip, followed by the
    /// schema name so the engine can still be told apart in `pg_stat_activity`.
    pub async fn start_ext(dir: &Path, ext: crate::extwrites::Config) -> Result<Self, String> {
        Self::start_clock(dir, Some(ext), clock::system()).await
    }

    /// `start_ext` (or `start` with no worker, if `ext` is `None`) with the clock that times the
    /// rounds of the alerts and of the external-writes watchdog: see [`turn`].
    pub async fn start_clock(
        dir: &Path,
        ext: Option<crate::extwrites::Config>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, String> {
        Self::start_inner(
            dir,
            false,
            crate::access::Mode::Enforce,
            crate::deploy::ScenesSource::Dir,
            ext,
            NodeRuntime::off(),
            clock,
            None,
            None,
        )
        .await
    }

    /// `start_with_config` with no worker, and with the alerts and the clock that times their rounds
    /// given (see [`turn`]): nothing of `VITRAL_ALERT*` is read.
    pub async fn start_alerts(
        dir: &Path,
        config: AuthAdminConfig,
        alerts: crate::alerts::Config,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, String> {
        Self::start_inner(
            dir,
            false,
            crate::access::Mode::Enforce,
            crate::deploy::ScenesSource::Dir,
            None,
            NodeRuntime::off(),
            clock,
            Some(config),
            Some(alerts),
        )
        .await
    }

    /// `start` with the auth and admin settings given: the admin token, the master key, the switches,
    /// the proxies and OAuth do not come from the environment.
    pub async fn start_with_config(dir: &Path, worker: bool, config: AuthAdminConfig) -> Result<Self, String> {
        Self::start_inner(
            dir,
            worker,
            crate::access::Mode::Enforce,
            crate::deploy::ScenesSource::Dir,
            None,
            NodeRuntime::off(),
            clock::system(),
            Some(config),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_inner(
        dir: &Path,
        worker: bool,
        access: crate::access::Mode,
        source: crate::deploy::ScenesSource,
        ext: Option<crate::extwrites::Config>,
        node: NodeRuntime,
        clock: Arc<dyn Clock>,
        config: Option<AuthAdminConfig>,
        alerts: Option<crate::alerts::Config>,
    ) -> Result<Self, String> {
        let config = config.unwrap_or_else(AuthAdminConfig::from_env);
        // Tests start HTTP servers on 127.0.0.1; the rest of the internal network stays blocked.
        crate::netguard::allow_loopback(true);
        let database_url =
            std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
        let admin = db::admin_pool(&database_url).await?;
        let schema = db::schema_name();
        db::create_schema(&admin, &schema).await?;
        let file_root = std::env::temp_dir().join(format!("vitral-files-{schema}"));
        if let Err(err) = std::fs::create_dir_all(&file_root) {
            let _ = db::drop_schema(&admin, &schema).await;
            return Err(err.to_string());
        }
        // `application_name` = schema: an advisory lock covers the whole database and tests
        // run concurrently. This shows which engine is waiting.
        let app = match &ext {
            Some(_) => format!("{}-{schema}", crate::extwrites::ENGINE_APP),
            None => schema.clone(),
        };
        let (pool, _opts) = match db::pool_for_app(&database_url, &schema, &app).await {
            Ok(pair) => pair,
            Err(err) => {
                let _ = db::drop_schema(&admin, &schema).await;
                let _ = std::fs::remove_dir_all(&file_root);
                return Err(err);
            }
        };
        // `VITRAL_NODE` is never read here (the caller passes the runtime); the external-writes
        // variables are, unless the caller passes a configuration.
        let ext = match ext {
            Some(ext) => Ok(ext),
            None => crate::extwrites::Config::from_env(),
        };
        let booted = match ext {
            Ok(ext) => {
                Engine::boot_with_config(
                    pool,
                    dir,
                    worker,
                    file_root.clone(),
                    access,
                    source,
                    ext,
                    node,
                    clock,
                    config.clone(),
                    alerts,
                )
                .await
            }
            Err(err) => Err(err),
        };
        let engine = match booted {
            Ok(engine) => engine,
            Err(err) => {
                let _ = db::drop_schema(&admin, &schema).await;
                let _ = std::fs::remove_dir_all(&file_root);
                return Err(err);
            }
        };
        let listener = match server::serve(engine.clone(), "127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) => {
                engine.request_shutdown();
                let _ = db::drop_schema(&admin, &schema).await;
                let _ = std::fs::remove_dir_all(&file_root);
                return Err(err);
            }
        };
        let url = format!("ws://127.0.0.1:{}/", listener.port);
        // The WebSocket requires a credential. `WsClient::connect` authenticates with this server key.
        match crate::apikeys::create(engine.pool(), "harness").await {
            Ok(issued) => {
                ws_keys().lock().unwrap().insert(url.clone(), issued.plaintext);
            }
            Err(err) => {
                engine.request_shutdown();
                let _ = db::drop_schema(&admin, &schema).await;
                let _ = std::fs::remove_dir_all(&file_root);
                return Err(err);
            }
        }
        Ok(Self {
            url,
            engine,
            file_root,
            schema,
            admin,
            serve: listener.handle,
            config,
        })
    }

    pub fn pool(&self) -> &PgPool {
        self.engine.pool()
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    pub fn fanout_count(&self, name: &str) -> u64 {
        self.engine.fanout_count(name)
    }

    /// A table-wide external change of `table` is held back by this engine.
    pub fn wide_held(&self, table: &str) -> bool {
        self.engine.wide_held(table)
    }

    /// Replaces the test hooks of this engine's data browser (`Default`: none).
    pub fn set_browser_hooks(&self, hooks: crate::databrowse::TestHooks) {
        self.engine.data_browser().set_hooks(hooks);
    }

    pub async fn tick_job(&self) -> Result<crate::jobs::JobTick, String> {
        self.engine.tick_job().await
    }

    /// Boots another engine (no worker, no HTTP server) on this server's schema, with its own pool,
    /// as a restart would, and with the auth and admin settings this server started with. The schema
    /// is not created or dropped here: `shutdown` (or drop) of this
    /// `TestServer` still cleans it up. The caller shuts the returned engine down and closes its
    /// pool before that.
    pub async fn boot_again(
        &self,
        dir: &Path,
        access: crate::access::Mode,
        source: crate::deploy::ScenesSource,
    ) -> Result<Arc<Engine>, String> {
        let database_url =
            std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
        let (pool, _opts) = db::pool_for_app(&database_url, &self.schema, &self.schema).await?;
        // The rest is what `Engine::boot_with_source` does.
        Engine::boot_with_config(
            pool,
            dir,
            false,
            self.file_root.clone(),
            access,
            source,
            crate::extwrites::Config::from_env()?,
            NodeRuntime::from_env()?,
            clock::system(),
            self.config.clone(),
            None,
        )
        .await
    }

    /// Restarts the engine on the same schema with the capture configured as given: the running
    /// engine is stopped and its pool closed, then a new one boots on the same database and is
    /// served at a new `url`. Clients of the old engine are cut off; connect again with
    /// `WsClient::connect(&server.url)`. A test may call `engine.request_shutdown()` first to write
    /// to the database while no engine is running. The new engine enforces access, reads its scenes
    /// from `dir` and runs no worker, whatever the first one did. It keeps the auth and admin settings.
    pub async fn restart_ext(&mut self, dir: &Path, ext: crate::extwrites::Config) -> Result<(), String> {
        let database_url =
            std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required".to_string())?;
        // Take the key before the port is freed: another server may bind the same port after that.
        let key = ws_keys().lock().unwrap().remove(&self.url);
        self.engine.request_shutdown();
        self.serve.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.engine.pool().close().await;
        let app = format!("{}-{}", crate::extwrites::ENGINE_APP, self.schema);
        let (pool, _opts) = db::pool_for_app(&database_url, &self.schema, &app).await?;
        let engine = Engine::boot_with_config(
            pool,
            dir,
            false,
            self.file_root.clone(),
            crate::access::Mode::Enforce,
            crate::deploy::ScenesSource::Dir,
            ext,
            NodeRuntime::off(),
            clock::system(),
            self.config.clone(),
            None,
        )
        .await?;
        let listener = match server::serve(engine.clone(), "127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) => {
                engine.request_shutdown();
                engine.pool().close().await;
                return Err(err);
            }
        };
        let url = format!("ws://127.0.0.1:{}/", listener.port);
        // The key lives in the database, so the one issued at the first start still works.
        if let Some(key) = key {
            ws_keys().lock().unwrap().insert(url.clone(), key);
        }
        self.engine = engine;
        self.serve = listener.handle;
        self.url = url;
        Ok(())
    }

    pub async fn shutdown(self) {
        self.engine.request_shutdown();
        self.serve.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = db::drop_schema(&self.admin, &self.schema).await;
        let _ = std::fs::remove_dir_all(&self.file_root);
        self.engine.pool().close().await;
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.engine.request_shutdown();
        self.serve.abort();
        let admin = self.admin.clone();
        let schema = self.schema.clone();
        let file_root = self.file_root.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = db::drop_schema(&admin, &schema).await;
            });
        }
        let _ = std::fs::remove_dir_all(&file_root);
    }
}

/// One round of the loop that sleeps `every` on `clock` (the alerts or the watchdog of the engine
/// started with it). Waits until the loop is asleep, so the advance is not lost on a round still
/// running, then until it sleeps again: the round is over when this returns.
pub async fn turn(clock: &ManualClock, every: Duration) {
    let round = async {
        clock.sleeping().await;
        clock.advance(every);
        clock.sleeping().await;
    };
    tokio::time::timeout(Duration::from_secs(30), round)
        .await
        .expect("the loop did not go back to sleep");
}

pub fn scenes_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scenes")
}

/// Requests a fan-out and waits for it to finish, including one already in progress
/// (it is flagged for another pass). The commit of a mutation that has already replied is
/// visible: this pass sees it.
pub async fn wait_fanout(engine: &Arc<Engine>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    engine.schedule_drain();
    loop {
        if !engine.fanout_pending() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fan-out did not finish"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Same as `wait_fanout`, and it also drains the socket: whatever the fan-out sent
/// is already in `results`.
pub async fn settle_fanout(engine: &Arc<Engine>, client: &WsClient) {
    wait_fanout(engine).await;
    let reply = client
        .sync()
        .await
        .expect("the socket did not confirm the end of fan-out");
    assert_eq!(reply["message"], "unknown message", "{reply}");
}

pub fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

pub async fn seed(
    pool: &PgPool,
    table: &str,
    id: &str,
    tenant: &str,
    mut data: Value,
) -> Result<(), String> {
    if let Some(obj) = data.as_object_mut() {
        obj.entry("id".to_string())
            .or_insert_with(|| Value::String(id.to_string()));
        obj.entry("tenantId".to_string())
            .or_insert_with(|| Value::String(tenant.to_string()));
    }
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES ($1, $2, $3, $4, 1)",
    )
    .bind(table)
    .bind(id)
    .bind(tenant)
    .bind(sqlx::types::Json(&data))
    .execute(pool)
    .await
    .map_err(|err| err.to_string())?;
    Ok(())
}

pub fn as_i64(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
        .unwrap_or_else(|| value.as_f64().unwrap_or(0.0) as i64)
}

fn ws_keys() -> &'static Mutex<std::collections::HashMap<String, String>> {
    static KEYS: std::sync::OnceLock<Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    KEYS.get_or_init(Default::default)
}

pub struct WsClient {
    out: tokio::sync::mpsc::UnboundedSender<String>,
    log: Arc<Mutex<Vec<Value>>>,
    notify: Arc<Notify>,
    cursor: Mutex<usize>,
    tasks: Vec<JoinHandle<()>>,
}

impl WsClient {
    /// Connects and authenticates with the server key of the `TestServer` at that URL.
    pub async fn connect(url: &str) -> Result<Self, String> {
        let client = Self::connect_anonymous(url).await?;
        let key = ws_keys().lock().unwrap().get(url).cloned();
        if let Some(key) = key {
            client.authenticate(Some(&key)).await?;
        }
        Ok(client)
    }

    /// Sends `authenticate` and waits for `authenticated`; error if the engine rejects it.
    pub async fn authenticate(&self, token: Option<&str>) -> Result<Value, String> {
        let id = format!("auth-{}", ulid::Ulid::new());
        self.send(&serde_json::json!({"type": "authenticate", "id": id, "token": token}))
            .await?;
        let reply = self
            .wait_match(
                |msg| msg.get("id").and_then(Value::as_str) == Some(id.as_str()),
                Duration::from_secs(30),
            )
            .await?;
        if reply.get("type").and_then(Value::as_str) == Some("authenticated") {
            Ok(reply)
        } else {
            Err(reply
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("authenticate failed")
                .to_string())
        }
    }

    /// Connects without sending a credential.
    pub async fn connect_anonymous(url: &str) -> Result<Self, String> {
        let mut last = "cannot connect".to_string();
        for _ in 0..50 {
            match tokio_tungstenite::connect_async(url).await {
                Ok((socket, _)) => {
                    let (mut sink, mut stream) = socket.split();
                    let (out, mut incoming) = tokio::sync::mpsc::unbounded_channel::<String>();
                    let write = tokio::spawn(async move {
                        while let Some(text) = incoming.recv().await {
                            if sink.send(Message::text(text)).await.is_err() {
                                break;
                            }
                        }
                    });
                    let log = Arc::new(Mutex::new(Vec::new()));
                    let notify = Arc::new(Notify::new());
                    let log_read = log.clone();
                    let notify_read = notify.clone();
                    let read = tokio::spawn(async move {
                        while let Some(message) = stream.next().await {
                            let Ok(message) = message else { break };
                            let Message::Text(text) = message else {
                                continue;
                            };
                            let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                                continue;
                            };
                            log_read.lock().unwrap().push(value);
                            notify_read.notify_one();
                        }
                    });
                    return Ok(Self {
                        out,
                        log,
                        notify,
                        cursor: Mutex::new(0),
                        tasks: vec![write, read],
                    });
                }
                Err(err) => {
                    last = err.to_string();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
        Err(last)
    }

    pub async fn send(&self, value: &Value) -> Result<(), String> {
        let text = serde_json::to_string(value).map_err(|err| err.to_string())?;
        self.out
            .send(text)
            .map_err(|_| "socket closed".to_string())
    }

    pub async fn roundtrip(&self, value: Value, id: &str) -> Result<Value, String> {
        self.send(&value).await?;
        let id = id.to_string();
        self.wait_match(
            move |msg| {
                msg.get("id").and_then(Value::as_str) == Some(id.as_str())
                    && matches!(
                        msg.get("type").and_then(Value::as_str),
                        Some("result") | Some("mutation_ok") | Some("error")
                    )
            },
            Duration::from_secs(30),
        )
        .await
    }

    pub async fn subscribe(&self, id: &str, func: &str, args: Value) -> Result<Value, String> {
        self.roundtrip(
            serde_json::json!({"type": "subscribe", "id": id, "fn": func, "args": args}),
            id,
        )
        .await
    }

    pub async fn mutate(&self, id: &str, func: &str, args: Value) -> Result<Value, String> {
        self.roundtrip(
            serde_json::json!({"type": "mutation", "id": id, "fn": func, "args": args}),
            id,
        )
        .await
    }

    pub fn results(&self, id: &str) -> Vec<Value> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|msg| {
                msg.get("type").and_then(Value::as_str) == Some("result")
                    && msg.get("id").and_then(Value::as_str) == Some(id)
            })
            .cloned()
            .collect()
    }

    /// Everything the server sent for `id` (`result`, `error`, …), in order.
    pub fn messages(&self, id: &str) -> Vec<Value> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|msg| msg.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
            .collect()
    }

    /// A message the server answers right away, with no quota and no fan-out. When it
    /// returns, this socket has already read everything sent to it before.
    pub async fn sync(&self) -> Result<Value, String> {
        let id = format!("sync-{}", ulid::Ulid::new());
        self.roundtrip(serde_json::json!({"type": "sync", "id": id}), &id)
            .await
    }

    /// The latest `result` for `id`, if it satisfies `pred`. Looks at the whole log: the
    /// `wait_match` cursor is single-pass and would miss a message that arrived before
    /// another one that was already consumed. An older result that matches does not
    /// count when the latest one does not.
    pub async fn wait_result<F>(
        &self,
        id: &str,
        mut pred: F,
        timeout: Duration,
    ) -> Result<Value, String>
    where
        F: FnMut(&Value) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            {
                let log = self.log.lock().unwrap();
                let latest = log.iter().rev().find(|msg| {
                    msg.get("type").and_then(Value::as_str) == Some("result")
                        && msg.get("id").and_then(Value::as_str) == Some(id)
                });
                if let Some(msg) = latest
                    && pred(msg)
                {
                    return Ok(msg.clone());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let log = self.log.lock().unwrap();
                return Err(format!("timed out waiting for result {id}: {log:?}"));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    pub async fn wait_match<F>(&self, mut pred: F, timeout: Duration) -> Result<Value, String>
    where
        F: FnMut(&Value) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let log = self.log.lock().unwrap();
                let mut cursor = self.cursor.lock().unwrap();
                while *cursor < log.len() {
                    let msg = log[*cursor].clone();
                    *cursor += 1;
                    if pred(&msg) {
                        return Ok(msg);
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let log = self.log.lock().unwrap();
                return Err(format!("timed out waiting for message: {log:?}"));
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }
}

impl Drop for WsClient {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
