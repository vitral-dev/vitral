//! The warm set of Node workers: at most `VITRAL_NODE_WORKERS` processes, one invocation at a time
//! on each.
//!
//! A worker is keyed by the artifact hash it loaded and the env version of the app unit that
//! owns it (its variables are sent per call, but module-level code may have read them already).
//! A call reuses an idle worker with the same key, or starts one. A worker goes back to idle only
//! if it is healthy: it did not time out, left no work behind, was not sent a stale callback,
//! has not reached its invocation cap and its env version is still the latest the pool has seen.
//! Dropping the future of a call kills the worker it was using.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock};

use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio::time::{Instant, timeout_at};

use super::config::{Egress, Mode, NodeConfig};
use super::egress::EgressProxy;
use super::worker::{Declared, NodeError, NodeHost, NodeWorker, warn_spawn_unsafe};

/// A bundled `"use node"` module: `hash` identifies the content, `source` is the ES module.
#[derive(Debug, Clone)]
pub struct Artifact {
    pub hash: String,
    pub source: String,
}

/// Most distinct artifact hashes whose latest env version is remembered. Past it the table is
/// cleared: the cost is one stale idle worker reused once, never a wrong answer.
const MAX_TRACKED_HASHES: usize = 1024;

struct Idle {
    worker: NodeWorker,
    hash: String,
    env_version: i64,
}

#[derive(Default)]
struct State {
    /// Least recently used first.
    idle: Vec<Idle>,
    /// Calls holding a slot (each has, or is starting, a worker).
    active: usize,
    /// The highest env version seen per artifact hash.
    latest: HashMap<String, i64>,
}

impl State {
    fn note_version(&mut self, hash: &str, env_version: i64) {
        if self.latest.len() >= MAX_TRACKED_HASHES && !self.latest.contains_key(hash) {
            self.latest.clear();
        }
        let seen = self.latest.entry(hash.to_string()).or_insert(env_version);
        *seen = (*seen).max(env_version);
    }

    fn is_stale(&self, hash: &str, env_version: i64) -> bool {
        self.latest
            .get(hash)
            .is_some_and(|&seen| seen > env_version)
    }

    /// The most recently used idle worker for this key. Idle workers of an older env version of
    /// the same artifact can never be reused again: they are returned to be killed.
    fn take_idle(&mut self, hash: &str, env_version: i64) -> (Option<NodeWorker>, Vec<NodeWorker>) {
        let mut dead = Vec::new();
        let mut i = 0;
        while i < self.idle.len() {
            if self.idle[i].hash == hash && self.idle[i].env_version < env_version {
                dead.push(self.idle.remove(i).worker);
            } else {
                i += 1;
            }
        }
        let found = self
            .idle
            .iter()
            .rposition(|w| w.hash == hash && w.env_version == env_version)
            .map(|at| self.idle.remove(at).worker);
        (found, dead)
    }

    /// Makes room for one more process: the least recently used idle workers go while the pool
    /// would otherwise hold more than `workers` processes.
    fn evict(&mut self, workers: usize) -> Vec<NodeWorker> {
        let mut dead = Vec::new();
        while !self.idle.is_empty() && self.idle.len() + self.active > workers {
            dead.push(self.idle.remove(0).worker);
        }
        dead
    }
}

pub struct NodePool {
    cfg: NodeConfig,
    slots: Arc<Semaphore>,
    state: Arc<Mutex<State>>,
    spawned: AtomicU64,
    /// The egress proxy of `guarded` mode. Started with the pool when there is a runtime to run it
    /// on, otherwise at the first worker; it stops when the pool is dropped.
    egress: OnceLock<Result<EgressProxy, String>>,
}

static SAID_SIDECAR: Once = Once::new();
static SAID_DIRECT: Once = Once::new();

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// A call's hold on a slot and on its worker. Whatever way the call ends, including its future
/// being dropped, the slot is given back; the worker only goes back to idle if `keep` was set.
struct Lease {
    state: Arc<Mutex<State>>,
    worker: Option<NodeWorker>,
    hash: String,
    env_version: i64,
    keep: bool,
    /// Released after the state is updated (fields drop after `Drop::drop` runs), so a waiter that
    /// wakes up sees the idle worker.
    _permit: OwnedSemaphorePermit,
}

impl Lease {
    fn new(
        state: &Arc<Mutex<State>>,
        permit: OwnedSemaphorePermit,
        unit: &Artifact,
        env_version: i64,
    ) -> Self {
        lock(state).active += 1;
        Lease {
            state: state.clone(),
            worker: None,
            hash: unit.hash.clone(),
            env_version,
            keep: false,
            _permit: permit,
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut st = lock(&self.state);
        st.active -= 1;
        // A worker that is not kept is dropped here, and dropping a `NodeWorker` kills its
        // process group.
        if let Some(worker) = self.worker.take()
            && self.keep
            && !worker.should_recycle()
            && !st.is_stale(&self.hash, self.env_version)
        {
            st.idle.push(Idle {
                worker,
                hash: std::mem::take(&mut self.hash),
                env_version: self.env_version,
            });
        }
    }
}

impl NodePool {
    /// `None` when Node actions cannot run in this process: `VITRAL_NODE` is unset, or it is
    /// `sidecar`, which is not implemented yet. Nothing is started here; workers start on demand.
    pub fn from_config(cfg: &NodeConfig) -> Option<NodePool> {
        match cfg.mode {
            Mode::Off => return None,
            Mode::Sidecar => {
                SAID_SIDECAR.call_once(|| {
                    eprintln!("vitral: node actions are unavailable: VITRAL_NODE=sidecar is not implemented yet");
                });
                return None;
            }
            Mode::SpawnUnsafe => warn_spawn_unsafe(),
        }
        if cfg.egress == Egress::Direct {
            SAID_DIRECT.call_once(|| {
                eprintln!(
                    "vitral: WARNING: VITRAL_NODE_EGRESS=direct. Node workers connect to the network directly: \
                     nothing refuses internal addresses (localhost, private ranges, cloud metadata) for them."
                );
            });
        }
        let pool = NodePool {
            cfg: cfg.clone(),
            slots: Arc::new(Semaphore::new(cfg.workers)),
            state: Arc::default(),
            spawned: AtomicU64::new(0),
            egress: OnceLock::new(),
        };
        if cfg.egress == Egress::Guarded && tokio::runtime::Handle::try_current().is_ok() {
            let _ = pool.egress_url();
        }
        Some(pool)
    }

    /// The URL workers use as their proxy, starting the proxy on first use. `None` when egress is
    /// `direct`.
    fn egress_url(&self) -> Result<Option<String>, NodeError> {
        if self.cfg.egress == Egress::Direct {
            return Ok(None);
        }
        let started = self.egress.get_or_init(|| {
            let proxy = EgressProxy::start()
                .map_err(|e| format!("could not start the egress proxy: {e}"))?;
            eprintln!(
                "vitral: node egress: guarded proxy on {}. In spawn-unsafe it is advisory: it only sees connections that go through it, and a raw socket or a custom agent bypasses it.",
                proxy.addr()
            );
            Ok(proxy)
        });
        match started {
            Ok(proxy) => Ok(Some(proxy.url())),
            Err(message) => Err(NodeError::Unavailable(message.clone())),
        }
    }

    /// The egress proxy, if it runs (guarded mode, after the first worker or startup).
    pub fn egress(&self) -> Option<&EgressProxy> {
        self.egress.get().and_then(|r| r.as_ref().ok())
    }

    /// The most workers (and so calls) at one time.
    pub fn workers(&self) -> usize {
        self.cfg.workers
    }

    /// Worker processes started so far.
    pub fn spawned(&self) -> u64 {
        self.spawned.load(Ordering::Relaxed)
    }

    /// Workers waiting for a call.
    pub fn idle(&self) -> usize {
        lock(&self.state).idle.len()
    }

    /// What the module of `unit` exports (a deploy asks, to register its actions). It runs on a
    /// worker of its own, started for this and dropped (killed) after: the module's top-level code
    /// runs here, so a worker that served it is not kept for calls. Takes a slot like a call.
    pub async fn analyze(
        &self,
        unit: &Artifact,
        deadline: Instant,
    ) -> Result<Vec<Declared>, NodeError> {
        let _permit = match timeout_at(deadline, self.slots.clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(NodeError::Unavailable("the node pool is closed".into())),
            Err(_) => return Err(NodeError::Busy),
        };
        let proxy = self.egress_url()?;
        let mut worker = timeout_at(deadline, NodeWorker::spawn(&self.cfg, proxy.as_deref()))
            .await
            .map_err(|_| NodeError::Busy)??;
        self.spawned.fetch_add(1, Ordering::Relaxed);
        timeout_at(deadline, worker.load(&unit.source, &unit.hash))
            .await
            .map_err(|_| NodeError::Busy)??;
        timeout_at(deadline, worker.analyze())
            .await
            .map_err(|_| NodeError::Timeout)?
    }

    /// Runs action `name` of `unit` on a warm worker, or on a new one. `deadline` covers the wait
    /// for a slot, starting and loading a worker, and the call itself: if the call has not started
    /// by then (every worker busy, or the worker still starting) the answer is `NodeError::Busy`.
    pub async fn run(
        &self,
        unit: &Artifact,
        env_version: i64,
        name: &str,
        args: &Value,
        env: &BTreeMap<String, String>,
        deadline: Instant,
        host: &dyn NodeHost,
    ) -> Result<Value, NodeError> {
        let permit = match timeout_at(deadline, self.slots.clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(NodeError::Unavailable("the node pool is closed".into())),
            Err(_) => return Err(NodeError::Busy),
        };
        self.run_leased(permit, unit, env_version, name, args, env, deadline, host)
            .await
    }

    /// `run` for an action called by another action, which already holds a worker. It never waits
    /// for a slot: with the pool full the answer is `NodeError::Busy` at once. Waiting could
    /// deadlock, every worker held by an action that waits for one more.
    pub async fn run_nested(
        &self,
        unit: &Artifact,
        env_version: i64,
        name: &str,
        args: &Value,
        env: &BTreeMap<String, String>,
        deadline: Instant,
        host: &dyn NodeHost,
    ) -> Result<Value, NodeError> {
        let permit = match self.slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::NoPermits) => return Err(NodeError::Busy),
            Err(TryAcquireError::Closed) => {
                return Err(NodeError::Unavailable("the node pool is closed".into()));
            }
        };
        self.run_leased(permit, unit, env_version, name, args, env, deadline, host)
            .await
    }

    async fn run_leased(
        &self,
        permit: OwnedSemaphorePermit,
        unit: &Artifact,
        env_version: i64,
        name: &str,
        args: &Value,
        env: &BTreeMap<String, String>,
        deadline: Instant,
        host: &dyn NodeHost,
    ) -> Result<Value, NodeError> {
        let mut lease = Lease::new(&self.state, permit, unit, env_version);
        self.checkout(&mut lease, unit, deadline).await?;
        let worker = lease.worker.as_mut().expect("checkout sets the worker");
        let out = worker.invoke(name, args, env, deadline, host).await;
        // Still not `keep` if the future is dropped before this line.
        lease.keep = true;
        out
    }

    /// Puts a worker for `unit` in the lease: an idle one that is still alive, or a new one.
    async fn checkout(
        &self,
        lease: &mut Lease,
        unit: &Artifact,
        deadline: Instant,
    ) -> Result<(), NodeError> {
        let env_version = lease.env_version;
        loop {
            let (found, stale) = {
                let mut st = lock(&self.state);
                st.note_version(&unit.hash, env_version);
                st.take_idle(&unit.hash, env_version)
            };
            stale.into_iter().for_each(drop);
            let Some(worker) = found else { break };
            // From here the lease owns it, so a dropped future still kills it.
            lease.worker = Some(worker);
            let worker = lease.worker.as_mut().expect("just set");
            // The process may have died while idle, or sent something nobody asked for. Answering
            // can block on a worker that does not read its stdin, so it is bounded too: the lease
            // still owns the worker, which is killed when the call gives up.
            timeout_at(deadline, worker.refuse_stale())
                .await
                .map_err(|_| NodeError::Busy)?;
            if !worker.should_recycle() {
                return Ok(());
            }
            lease.worker = None;
        }
        let evicted = lock(&self.state).evict(self.cfg.workers);
        evicted.into_iter().for_each(drop);
        // The call did not start by its deadline (slow slot, slow start): the same answer as no
        // slot in time, not the action's own timeout.
        let proxy = self.egress_url()?;
        let worker = timeout_at(deadline, NodeWorker::spawn(&self.cfg, proxy.as_deref()))
            .await
            .map_err(|_| NodeError::Busy)??;
        self.spawned.fetch_add(1, Ordering::Relaxed);
        lease.worker = Some(worker);
        let worker = lease.worker.as_mut().expect("just set");
        timeout_at(deadline, worker.load(&unit.source, &unit.hash))
            .await
            .map_err(|_| NodeError::Busy)??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::config::Egress;
    use crate::node::resolve::resolve_node_from_env;
    use crate::node::worker::Op;
    use futures_util::future::BoxFuture;
    use serde_json::json;
    use std::time::Duration;

    fn have_node() -> bool {
        let ok = resolve_node_from_env(None).is_ok();
        if !ok {
            eprintln!("skipping: `node` is not on PATH");
        }
        ok
    }

    fn cfg(workers: usize) -> NodeConfig {
        NodeConfig {
            mode: Mode::SpawnUnsafe,
            workers,
            egress: Egress::Guarded,
            node_bin: None,
        }
    }

    fn pool(workers: usize) -> NodePool {
        NodePool::from_config(&cfg(workers)).expect("spawn-unsafe makes a pool")
    }

    fn soon(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[tokio::test]
    async fn analyze_reads_the_exports_on_a_worker_that_is_not_kept() {
        if !have_node() {
            return;
        }
        let p = pool(1);
        let unit = Artifact {
            hash: "analyzed".into(),
            source: r#"
                export const a = { args: { n: { t: "number" } }, access: "user", handler: () => 1 };
                export const b = { handler: () => 2 };
                export const nope = 3;
            "#
            .into(),
        };
        let mut found = p.analyze(&unit, soon(20_000)).await.unwrap();
        found.sort_by(|x, y| x.name.cmp(&y.name));
        assert_eq!(found.len(), 2);
        assert_eq!(
            (found[0].name.as_str(), &found[0].access, &found[0].args),
            ("a", &json!("user"), &json!({"n": {"t": "number"}}))
        );
        assert_eq!(
            (found[1].name.as_str(), &found[1].access, &found[1].args),
            ("b", &Value::Null, &json!({}))
        );
        assert_eq!(
            p.idle(),
            0,
            "the worker that ran the module's top level is not reused"
        );
        let bad = Artifact {
            hash: "bad".into(),
            source: "export const = ;".into(),
        };
        assert!(matches!(
            p.analyze(&bad, soon(20_000)).await,
            Err(NodeError::Load(_))
        ));
    }

    fn unit(hash: &str, source: &str) -> Artifact {
        Artifact {
            hash: hash.into(),
            source: source.into(),
        }
    }

    const PID: &str = r#"
        export const pid = { handler: () => process.pid };
        export const boom = { handler: () => { throw new Error("nope"); } };
        export const sleep = { handler: async (_ctx, a) => { await new Promise((r) => setTimeout(r, a.ms)); return process.pid; } };
        export const leak = { handler: () => { setTimeout(() => {}, 60000); return process.pid; } };
        export const hang = { handler: async () => { console.log(process.pid); await new Promise(() => setTimeout(() => {}, 60000)); } };
    "#;

    /// What the engine answers to `auth` for a job.
    fn nobody() -> Value {
        json!({"kind": "system", "identity": null, "server": null})
    }

    #[derive(Default)]
    struct Quiet {
        lines: Mutex<Vec<String>>,
    }

    impl NodeHost for Quiet {
        fn call(&self, op: Op, _: String, _: Value) -> BoxFuture<'_, Result<Value, String>> {
            let out = if op == Op::Auth {
                nobody()
            } else {
                Value::Null
            };
            Box::pin(async move { Ok(out) })
        }
        fn log(&self, _: &str, message: &str) {
            self.lines.lock().unwrap().push(message.to_string());
        }
    }

    async fn call(
        pool: &NodePool,
        unit: &Artifact,
        env_version: i64,
        name: &str,
        args: Value,
    ) -> Result<Value, NodeError> {
        pool.run(
            unit,
            env_version,
            name,
            &args,
            &BTreeMap::new(),
            soon(10_000),
            &Quiet::default(),
        )
        .await
    }

    /// A host whose `runAction` runs the named action of the same unit on the pool, the way
    /// `actions::run_node` runs a nested Node action.
    struct Nesting<'p> {
        pool: &'p NodePool,
        unit: &'p Artifact,
    }

    impl NodeHost for Nesting<'_> {
        fn call(&self, op: Op, name: String, args: Value) -> BoxFuture<'_, Result<Value, String>> {
            Box::pin(async move {
                if op == Op::Auth {
                    return Ok(nobody());
                }
                if op != Op::Action {
                    return Ok(Value::Null);
                }
                self.pool
                    .run_nested(
                        self.unit,
                        1,
                        &name,
                        &args,
                        &BTreeMap::new(),
                        soon(10_000),
                        &Quiet::default(),
                    )
                    .await
                    .map_err(|e| e.to_string())
            })
        }
        fn log(&self, _: &str, _: &str) {}
    }

    const NESTED: &str = r#"
        export const pid = { handler: () => process.pid };
        export const caller = { handler: async (ctx) => {
            try { return [process.pid, await ctx.runAction("pid", {})]; } catch (e) { return e.message; }
        } };
    "#;

    #[tokio::test]
    async fn a_nested_call_never_waits_for_a_slot_the_pool_does_not_have() {
        if !have_node() {
            return;
        }
        let u = unit("nested", NESTED);
        // One worker, held by the outer action: the nested call cannot wait for it. It answers
        // `server busy` at once (not after the 10 s deadline), and the outer action finishes.
        let one = pool(1);
        let started = std::time::Instant::now();
        let host = Nesting {
            pool: &one,
            unit: &u,
        };
        let out = one
            .run(
                &u,
                1,
                "caller",
                &json!({}),
                &BTreeMap::new(),
                soon(10_000),
                &host,
            )
            .await
            .unwrap();
        assert_eq!(out, json!(crate::isolate::BUSY));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        // With a second slot the nested action runs, on another worker.
        let two = pool(2);
        let host = Nesting {
            pool: &two,
            unit: &u,
        };
        let out = two
            .run(
                &u,
                1,
                "caller",
                &json!({}),
                &BTreeMap::new(),
                soon(10_000),
                &host,
            )
            .await
            .unwrap();
        let pids = out.as_array().expect("both pids");
        assert_ne!(pids[0], pids[1]);
        assert_eq!(two.spawned(), 2);
    }

    #[tokio::test]
    async fn a_full_pool_of_callers_does_not_deadlock_on_nested_calls() {
        if !have_node() {
            return;
        }
        let u = unit("nested", NESTED);
        let pool = pool(2);
        // Two outer actions hold both slots and each calls another action: with waiting, each would
        // sit on its worker until the deadline. Both finish now, with `server busy`.
        let (a, b) = {
            let (ha, hb) = (
                Nesting {
                    pool: &pool,
                    unit: &u,
                },
                Nesting {
                    pool: &pool,
                    unit: &u,
                },
            );
            let (env_a, env_b) = (BTreeMap::new(), BTreeMap::new());
            let args = json!({});
            tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(
                    pool.run(&u, 1, "caller", &args, &env_a, soon(20_000), &ha),
                    pool.run(&u, 1, "caller", &args, &env_b, soon(20_000), &hb),
                )
            })
            .await
            .expect("neither call waited for the other's worker")
        };
        // Whichever of them found the other's slot taken got `server busy`; none hung.
        for out in [a.unwrap(), b.unwrap()] {
            let busy = out == json!(crate::isolate::BUSY);
            let ran = out.as_array().is_some();
            assert!(busy || ran, "{out}");
        }
    }

    async fn pid(pool: &NodePool, unit: &Artifact, env_version: i64) -> u64 {
        call(pool, unit, env_version, "pid", json!({}))
            .await
            .expect("pid")
            .as_u64()
            .unwrap()
    }

    fn alive(pid: u64) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    async fn gone(pid: u64) -> bool {
        for _ in 0..100 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[test]
    fn only_spawn_unsafe_makes_a_pool() {
        let mut c = cfg(2);
        assert!(NodePool::from_config(&c).is_some());
        c.mode = Mode::Off;
        assert!(NodePool::from_config(&c).is_none());
        c.mode = Mode::Sidecar;
        assert!(NodePool::from_config(&c).is_none());
    }

    #[tokio::test]
    async fn a_warm_worker_serves_the_next_call() {
        if !have_node() {
            return;
        }
        let pool = pool(2);
        let u = unit("h1", PID);
        let a = pid(&pool, &u, 1).await;
        let b = pid(&pool, &u, 1).await;
        assert_eq!(a, b, "the second call should reuse the worker");
        assert_eq!(pool.spawned(), 1);
        assert_eq!(pool.idle(), 1);
    }

    #[tokio::test]
    async fn a_failing_handler_leaves_the_worker_warm() {
        if !have_node() {
            return;
        }
        let pool = pool(1);
        let u = unit("h1", PID);
        let a = pid(&pool, &u, 1).await;
        let err = call(&pool, &u, 1, "boom", json!({})).await.unwrap_err();
        assert!(matches!(err, NodeError::Handler(m) if m == "nope"));
        assert_eq!(pid(&pool, &u, 1).await, a);
        assert_eq!(pool.spawned(), 1);
    }

    #[tokio::test]
    async fn a_new_env_version_gets_a_new_worker() {
        if !have_node() {
            return;
        }
        let pool = pool(4);
        let u = unit("h1", PID);
        let old = pid(&pool, &u, 1).await;
        let new = pid(&pool, &u, 2).await;
        assert_ne!(old, new);
        assert_eq!(pool.spawned(), 2);
        // The worker of the old version was dropped, not kept for a version that cannot come back.
        assert_eq!(pool.idle(), 1);
        assert!(gone(old).await);
        // And a late call that still carries the old version does not park its worker.
        assert_ne!(pid(&pool, &u, 1).await, new);
        assert_eq!(pool.idle(), 1);
    }

    #[tokio::test]
    async fn leftover_work_recycles_the_worker() {
        if !have_node() {
            return;
        }
        let pool = pool(1);
        let u = unit("h1", PID);
        let leaked = call(&pool, &u, 1, "leak", json!({}))
            .await
            .unwrap()
            .as_u64()
            .unwrap();
        assert_eq!(pool.idle(), 0, "a worker with a live timer is not kept");
        let next = pid(&pool, &u, 1).await;
        assert_ne!(leaked, next);
        assert!(gone(leaked).await);
        assert_eq!(pool.spawned(), 2);
    }

    #[tokio::test]
    async fn another_artifact_takes_the_place_of_an_idle_worker() {
        if !have_node() {
            return;
        }
        let pool = pool(1);
        let a = pid(&pool, &unit("a", PID), 1).await;
        let b = pid(&pool, &unit("b", PID), 1).await;
        assert_ne!(a, b);
        assert!(gone(a).await);
        assert_eq!(pool.idle(), 1);
    }

    #[tokio::test]
    async fn a_dropped_call_kills_its_worker() {
        if !have_node() {
            return;
        }
        let pool = pool(1);
        let u = unit("h1", PID);
        // Warm the worker first, so the 1.5 s below is not spent on a cold start and a load.
        pid(&pool, &u, 1).await;
        let host = Quiet::default();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(1500),
            pool.run(
                &u,
                1,
                "hang",
                &json!({}),
                &BTreeMap::new(),
                soon(30_000),
                &host,
            ),
        )
        .await;
        assert!(cancelled.is_err());
        let pid: u64 = host
            .lines
            .lock()
            .unwrap()
            .first()
            .expect("the worker logged its pid")
            .parse()
            .unwrap();
        assert!(
            gone(pid).await,
            "the cancelled call's process is still running"
        );
        assert_eq!(pool.idle(), 0);
        // The slot came back: the pool still works.
        assert_ne!(self::pid(&pool, &u, 1).await, pid);
    }

    #[tokio::test]
    async fn a_timeout_kills_the_worker_and_frees_the_slot() {
        if !have_node() {
            return;
        }
        let pool = pool(1);
        let u = unit("h1", PID);
        let err = pool
            .run(
                &u,
                1,
                "hang",
                &json!({}),
                &BTreeMap::new(),
                soon(1500),
                &Quiet::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NodeError::Timeout), "{err}");
        assert_eq!(pool.idle(), 0);
        pid(&pool, &u, 1).await;
    }

    #[tokio::test]
    async fn one_worker_serves_one_call_at_a_time() {
        if !have_node() {
            return;
        }
        let pool = pool(1);
        let u = unit("h1", PID);
        let started = std::time::Instant::now();
        let (a, b) = tokio::join!(
            call(&pool, &u, 1, "sleep", json!({"ms": 400})),
            call(&pool, &u, 1, "sleep", json!({"ms": 400})),
        );
        assert_eq!(
            a.unwrap(),
            b.unwrap(),
            "the second call reuses the only worker"
        );
        assert!(
            started.elapsed() >= Duration::from_millis(800),
            "the calls overlapped"
        );
        assert_eq!(pool.spawned(), 1);
    }

    #[tokio::test]
    async fn two_workers_run_two_calls_together() {
        if !have_node() {
            return;
        }
        let pool = pool(2);
        let u = unit("h1", PID);
        // Warm both first, so the timing below is not a spawn.
        let (_, _) = tokio::join!(
            call(&pool, &u, 1, "sleep", json!({"ms": 100})),
            call(&pool, &u, 1, "sleep", json!({"ms": 100})),
        );
        // One call alone sets the scale (its sleep plus this runner's overhead); two overlapping
        // calls take about that long, two serialized ones about twice as long.
        let started = std::time::Instant::now();
        call(&pool, &u, 1, "sleep", json!({"ms": 600}))
            .await
            .unwrap();
        let single = started.elapsed();
        let started = std::time::Instant::now();
        let (a, b) = tokio::join!(
            call(&pool, &u, 1, "sleep", json!({"ms": 600})),
            call(&pool, &u, 1, "sleep", json!({"ms": 600})),
        );
        assert_ne!(a.unwrap(), b.unwrap());
        let pair = started.elapsed();
        assert!(
            pair < single.mul_f64(1.6),
            "the calls did not overlap: {pair:?} for two, {single:?} for one"
        );
        assert!(pool.idle() <= 2);
    }

    #[tokio::test]
    async fn the_deadline_bounds_the_wait_for_a_slot() {
        if !have_node() {
            return;
        }
        let pool = pool(1);
        let u = unit("h1", PID);
        let host = Quiet::default();
        let (first, second) =
            tokio::join!(call(&pool, &u, 1, "sleep", json!({"ms": 1200})), async {
                // Let the first call take the slot.
                tokio::time::sleep(Duration::from_millis(300)).await;
                let started = std::time::Instant::now();
                let out = pool
                    .run(&u, 1, "pid", &json!({}), &BTreeMap::new(), soon(200), &host)
                    .await;
                (out, started.elapsed())
            });
        first.expect("the call holding the slot is not affected");
        let (out, waited) = second;
        assert!(matches!(out, Err(NodeError::Busy)), "{out:?}");
        assert!(waited < Duration::from_millis(900), "waited {waited:?}");
    }
}
