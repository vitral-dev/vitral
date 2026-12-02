//! The engine's handle on one Node worker process (`spawn-unsafe`): start it, load an artifact,
//! analyze it, run invocations and serve its callbacks. `runner/worker.mjs` is the other end; the
//! protocol is described at the top of that file.
//!
//! One invocation at a time. A deadline, a protocol error or a dead process ends the worker; the
//! pool above (a later change) replaces it. A worker that finished normally can still be marked
//! for recycling: it left work behind, was sent a stale callback, or served enough invocations.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Once;
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use super::config::{Egress, Mode, NodeConfig};
use super::frame::{FrameError, MAX_FRAME_BYTES, read_frame, write_frame};
use super::invocation::{Accept, Invocations};
use super::resolve::resolve_node_from_env;

/// The worker script, passed to `node -e`: no file to place or clean up, and nothing on disk the
/// worker's user could replace. It stays well under the 128 KiB Linux allows for one argument.
const WORKER_SOURCE: &str = include_str!("../../runner/worker.mjs");

const SPAWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Importing the artifact runs its top-level code.
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
const ANALYZE_TIMEOUT: Duration = Duration::from_secs(10);

/// One action export of a module: `args` and `returns` are validators and `access` the declared
/// access, as JSON (`null` when not declared; `args` is `{}` by default).
#[derive(Debug, Clone, PartialEq)]
pub struct Declared {
    pub name: String,
    pub access: Value,
    pub args: Value,
    pub returns: Value,
}
/// Longest stderr line copied to the engine log.
const STDERR_LINE_MAX: usize = 2000;

#[derive(Debug)]
pub enum NodeError {
    /// `VITRAL_NODE` is unset, or names a mode that cannot start a worker here.
    Unavailable(String),
    Spawn(String),
    /// The artifact did not load (a syntax error, a throw at import).
    Load(String),
    /// The action threw or rejected. The worker is healthy.
    Handler(String),
    /// The deadline passed. The process was killed.
    Timeout,
    /// The process ended, or was already dead.
    Exited,
    /// Every worker was busy until the deadline, so the call never started.
    Busy,
    /// The worker broke the protocol. The process was killed.
    Protocol(String),
    Frame(FrameError),
}

impl std::fmt::Display for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NodeError::Unavailable(m) => write!(f, "node actions are unavailable: {m}"),
            NodeError::Spawn(m) => write!(f, "could not start the node worker: {m}"),
            NodeError::Load(m) => write!(f, "could not load the node artifact: {m}"),
            NodeError::Handler(m) => f.write_str(m),
            NodeError::Timeout => f.write_str("the node action timed out"),
            NodeError::Exited => f.write_str("the node worker is not running"),
            NodeError::Busy => f.write_str(crate::isolate::BUSY),
            NodeError::Protocol(m) => write!(f, "node worker protocol error: {m}"),
            NodeError::Frame(e) => write!(f, "node worker {e}"),
        }
    }
}

impl std::error::Error for NodeError {}

impl From<FrameError> for NodeError {
    fn from(e: FrameError) -> Self {
        NodeError::Frame(e)
    }
}

impl NodeError {
    /// Whether the worker's state is unknown after this error, so it must not be used again. Only
    /// the action's own failure leaves it usable. (A request the engine refuses to send is handled
    /// before it gets here: nothing was written, so nothing is out of step.)
    fn poisons(&self) -> bool {
        !matches!(self, NodeError::Handler(_))
    }
}

/// What a callback from Node asks of the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Query,
    Mutation,
    Action,
    /// Who is calling: the identity of the invocation, as `ctx.auth` shows it.
    Auth,
}

impl Op {
    fn parse(s: &str) -> Option<Op> {
        match s {
            "query" => Some(Op::Query),
            "mutation" => Some(Op::Mutation),
            "action" => Some(Op::Action),
            "auth" => Some(Op::Auth),
            _ => None,
        }
    }
}

/// The engine side of an invocation: where `ctx.runQuery`, `ctx.runMutation`, `ctx.runAction` and
/// `ctx.auth` and the logs of the live invocation go. Node has no `ctx.fetch`: its SDKs use the
/// real fetch.
///
/// The host is the invocation's context: it holds the caller's identity and what the call may do,
/// and it exists for this invocation only. A frame reaches it only with the live invocation id
/// (`Invocations::accept`), so a stale callback never gets the caller of a later call.
///
/// Calls may be concurrent (`Promise.all`, up to `MAX_IN_FLIGHT` at a time); each is its own future
/// and is dropped, unanswered, when the invocation ends first. `call` itself runs when the call
/// frame is read, in the order the frames arrived, and only the future it returns is awaited later:
/// whatever `call` does before returning (a mutation's step number) follows the action's call order.
pub trait NodeHost: Send + Sync {
    fn call(&self, op: Op, name: String, args: Value) -> BoxFuture<'_, Result<Value, String>>;
    /// A line of the live invocation. `level` is the console method that produced it.
    fn log(&self, level: &str, message: &str);
}

pub struct NodeWorker {
    child: Child,
    stdin: ChildStdin,
    frames: mpsc::Receiver<Result<Value, FrameError>>,
    reader: JoinHandle<()>,
    inv: Invocations,
    loaded: bool,
    dead: bool,
}

/// Callbacks of one invocation the engine answers at the same time. A well-behaved action makes a
/// handful at once (`Promise.all`); more would only hold memory while they wait for the tenant's
/// permits.
const MAX_IN_FLIGHT: usize = 16;

/// A callback being served: the worker's `seq` and the host's answer.
type Served<'a> = BoxFuture<'a, (Option<u64>, Result<Value, String>)>;

static WARN_UNSAFE: Once = Once::new();
static SAID_NODE: Once = Once::new();

/// Said once per process, at the first worker.
pub fn warn_spawn_unsafe() {
    WARN_UNSAFE.call_once(|| {
        eprintln!(
            "vitral: WARNING: VITRAL_NODE=spawn-unsafe. Node code runs under the engine's own OS user and can \
             read everything the engine can read, including VITRAL_MASTER_KEY and DATABASE_URL, and with them \
             every secret of every tenant. For local development only: never use it in production."
        );
    });
}

/// The only variables a worker starts with. `guarded`: every proxy variable (both cases, as
/// libraries differ) points at the engine's proxy, `NO_PROXY` is empty so loopback is not skipped
/// (the proxy refuses it), and `NODE_USE_ENV_PROXY` makes `fetch`, `http` and `https` honor them.
/// The worker talks to the engine over stdin and stdout, so nothing here is a callback address.
/// `direct`: nothing, and no guard.
fn egress_env(
    egress: Egress,
    proxy: Option<&str>,
) -> Result<Vec<(&'static str, String)>, NodeError> {
    match (egress, proxy) {
        (Egress::Direct, _) => Ok(Vec::new()),
        (Egress::Guarded, None) => Err(NodeError::Unavailable(
            "VITRAL_NODE_EGRESS=guarded but the egress proxy is not running".into(),
        )),
        (Egress::Guarded, Some(url)) => {
            let mut vars: Vec<_> = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
                .into_iter()
                .map(|name| (name, url.to_string()))
                .collect();
            vars.push(("NO_PROXY", String::new()));
            vars.push(("no_proxy", String::new()));
            vars.push(("NODE_USE_ENV_PROXY", "1".into()));
            Ok(vars)
        }
    }
}

impl NodeWorker {
    /// `proxy` is the URL of the engine's egress proxy (`EgressProxy::url`). With
    /// `VITRAL_NODE_EGRESS=guarded` it is required, and the worker is started to use it: a worker
    /// is never started guarded without one, so it can not silently go direct.
    pub async fn spawn(cfg: &NodeConfig, proxy: Option<&str>) -> Result<NodeWorker, NodeError> {
        match cfg.mode {
            Mode::Off => {
                return Err(NodeError::Unavailable("VITRAL_NODE is not set".into()));
            }
            Mode::Sidecar => {
                return Err(NodeError::Unavailable(
                    "VITRAL_NODE=sidecar is not implemented yet".into(),
                ));
            }
            Mode::SpawnUnsafe => warn_spawn_unsafe(),
        }
        // With a cleared environment the child has no PATH to look `node` up in, so the engine
        // resolves it against its own PATH and starts that absolute path.
        let node = resolve_node_from_env(cfg.node_bin.as_deref()).map_err(NodeError::Spawn)?;
        SAID_NODE.call_once(|| eprintln!("vitral: node worker: using {}", node.display()));
        // A cleared environment: the engine's variables (master key, database URL) stay out of
        // reach of the process environment.
        let mut command = Command::new(&node);
        command
            .args(["--input-type=module", "-e", WORKER_SOURCE])
            .env_clear()
            .envs(egress_env(cfg.egress, proxy)?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // Its own process group, so `kill` takes processes the action started along with it.
            .process_group(0);
        #[cfg(target_os = "linux")]
        // SAFETY: the closure only calls `prctl`, which is async-signal-safe. If the engine dies
        // without dropping the child (SIGKILL, abort), the worker dies too, even in a busy loop.
        // (The signal is tied to the thread that spawned it, and the engine spawns from a runtime
        // thread that lives as long as the runtime.)
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|e| NodeError::Spawn(format!("`{}` did not start: {e}", node.display())))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let mut stderr = child.stderr.take().expect("stderr is piped");
        // Keeps draining stderr so the worker never blocks on a full pipe; it ends with the process.
        tokio::spawn(async move {
            let mut line = Vec::new();
            let mut skipping = false;
            let mut buf = [0u8; 4096];
            loop {
                let n = match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                for &b in &buf[..n] {
                    if b == b'\n' {
                        log_stderr(&line, skipping);
                        line.clear();
                        skipping = false;
                    } else if line.len() < STDERR_LINE_MAX {
                        line.push(b);
                    } else {
                        skipping = true;
                    }
                }
            }
            if !line.is_empty() {
                log_stderr(&line, skipping);
            }
        });
        // Frames are read in a task and received from a channel: reading a frame is not
        // cancel-safe, and the invocation loop has to wait on frames and on callbacks at once.
        let (tx, frames) = mpsc::channel(64);
        let reader = tokio::spawn(async move {
            loop {
                match read_frame(&mut stdout).await {
                    Ok(Some(frame)) => {
                        if tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        break;
                    }
                }
            }
        });
        let mut worker = NodeWorker {
            child,
            stdin,
            frames,
            reader,
            inv: Invocations::new(),
            loaded: false,
            dead: false,
        };
        match timeout(SPAWN_TIMEOUT, worker.frames.recv()).await {
            Ok(Some(Ok(f))) if f["type"] == "ready" => Ok(worker),
            Ok(None) => {
                // The worker's own stderr message (Node too old, for one) is in the engine log.
                let status = worker
                    .child
                    .wait()
                    .await
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                Err(NodeError::Spawn(format!(
                    "the worker exited before it was ready ({status}); see the log above (Node.js 22 or newer is required, and 22.21 or newer with VITRAL_NODE_EGRESS=guarded)"
                )))
            }
            Ok(Some(_)) => {
                worker.kill().await;
                Err(NodeError::Spawn(
                    "the worker did not start with a ready frame".into(),
                ))
            }
            Err(_) => {
                worker.kill().await;
                Err(NodeError::Spawn(
                    "the worker did not become ready in time".into(),
                ))
            }
        }
    }

    /// Loads a bundled ES module. `hash` names it on disk and must be a plain token.
    pub async fn load(&mut self, artifact: &str, hash: &str) -> Result<(), NodeError> {
        let reply = self
            .request(
                json!({"type": "load", "artifact": artifact, "hash": hash}),
                "loaded",
                LOAD_TIMEOUT,
            )
            .await?;
        if reply["ok"] == true {
            self.loaded = true;
            Ok(())
        } else {
            Err(NodeError::Load(error_message(&reply)))
        }
    }

    /// The action exports of the loaded module, as the module declared them.
    pub async fn analyze(&mut self) -> Result<Vec<Declared>, NodeError> {
        let reply = self
            .request(json!({"type": "analyze"}), "analysis", ANALYZE_TIMEOUT)
            .await?;
        if reply["ok"] != true {
            return Err(NodeError::Load(error_message(&reply)));
        }
        let actions = reply["actions"]
            .as_array()
            .ok_or_else(|| NodeError::Protocol("analysis without actions".into()))?;
        actions
            .iter()
            .map(|a| {
                let name = a["name"]
                    .as_str()
                    .ok_or_else(|| NodeError::Protocol("action without a name".into()))?;
                Ok(Declared {
                    name: name.to_string(),
                    access: a["access"].clone(),
                    args: a["args"].clone(),
                    returns: a["returns"].clone(),
                })
            })
            .collect()
    }

    /// Runs action `name`. `env` is the app's variables: they are `process.env` for this call and
    /// nothing else is. At `deadline` the process is killed and the worker is dead.
    pub async fn invoke(
        &mut self,
        name: &str,
        args: &Value,
        env: &BTreeMap<String, String>,
        deadline: Instant,
        host: &dyn NodeHost,
    ) -> Result<Value, NodeError> {
        if self.dead {
            return Err(NodeError::Exited);
        }
        if !self.loaded {
            return Err(NodeError::Protocol("invoke before load".into()));
        }
        // Whatever an earlier invocation left in the pipe is stale by now.
        if timeout_at(deadline, self.refuse_stale()).await.is_err() {
            self.kill().await;
            return Err(NodeError::Timeout);
        }
        if self.dead {
            return Err(NodeError::Exited);
        }
        let id = self
            .inv
            .begin()
            .map_err(|e| NodeError::Protocol(e.to_string()))?;
        let frame = json!({"type": "invoke", "id": id, "name": name, "args": args, "env": env});
        let out = match timeout_at(deadline, write_frame(&mut self.stdin, &frame)).await {
            Ok(Ok(())) => match timeout_at(deadline, self.serve(host)).await {
                Ok(out) => out,
                Err(_) => Err(NodeError::Timeout),
            },
            // Refused before a byte was written: the worker has not heard of this invocation.
            Ok(Err(e @ FrameError::TooLarge(_))) => {
                self.inv.end();
                return Err(e.into());
            }
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(NodeError::Timeout),
        };
        if out.as_ref().is_err_and(NodeError::poisons) {
            self.kill().await;
        }
        // Revokes the id. From here a frame carrying it is stale.
        self.inv.end();
        out
    }

    /// Looks at what the worker sent while no invocation was live and refuses it: a callback gets
    /// an error reply, the frame is counted, and the worker is marked for recycling. Call it
    /// between invocations; `invoke` does it first.
    ///
    /// It stops after the first such frame. That already marks the worker for recycling, and a
    /// worker that keeps calling in a loop would otherwise be answered without end, and a reply
    /// can block once its stdin is full.
    pub async fn refuse_stale(&mut self) {
        match self.frames.try_recv() {
            Ok(Ok(frame)) => {
                let id = frame["id"].as_str().unwrap_or("");
                let _ = self.inv.accept(id);
                if frame["type"] == "call" {
                    let reply =
                        reply_frame(frame["seq"].as_u64(), Err("the invocation is over".into()));
                    if write_frame(&mut self.stdin, &reply).await.is_err() {
                        self.dead = true;
                    }
                }
            }
            Ok(Err(_)) | Err(mpsc::error::TryRecvError::Disconnected) => {
                self.dead = true;
                self.inv.mark_recycle();
            }
            Err(mpsc::error::TryRecvError::Empty) => {}
        }
    }

    /// The worker must be replaced rather than reused.
    pub fn should_recycle(&self) -> bool {
        // A live invocation here means `invoke` was dropped before it finished: the worker is
        // still running that call.
        self.dead || self.inv.is_live() || self.inv.should_recycle()
    }

    pub fn is_dead(&self) -> bool {
        self.dead
    }

    /// Frames refused for a stale or unknown invocation id.
    pub fn refused(&self) -> u64 {
        self.inv.refused()
    }

    pub fn served(&self) -> u64 {
        self.inv.served()
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn kill(&mut self) {
        self.kill_now();
        let _ = self.child.wait().await;
    }

    /// `kill` without waiting for the exit, for a caller that cannot await (a `Drop`). The runtime
    /// reaps the process afterwards (`kill_on_drop`).
    pub fn kill_now(&mut self) {
        self.dead = true;
        self.inv.mark_recycle();
        self.inv.end();
        if let Some(pid) = self.child.id() {
            // The worker leads its own process group (see `spawn`): this takes its children too.
            // SAFETY: plain syscall; the pid is the unreaped child's, so it is not reused yet.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
        }
        let _ = self.child.start_kill();
        self.reader.abort();
    }

    /// One request and its one answer, outside an invocation.
    async fn request(
        &mut self,
        frame: Value,
        expect: &str,
        limit: Duration,
    ) -> Result<Value, NodeError> {
        if self.dead {
            return Err(NodeError::Exited);
        }
        self.refuse_stale().await;
        if self.dead {
            return Err(NodeError::Exited);
        }
        let until = Instant::now() + limit;
        let out = match timeout_at(until, write_frame(&mut self.stdin, &frame)).await {
            // Refused before a byte was written: the worker is untouched.
            Ok(Err(e @ FrameError::TooLarge(_))) => return Err(e.into()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(NodeError::Timeout),
            Ok(Ok(())) => match timeout_at(until, self.frames.recv()).await {
                Err(_) => Err(NodeError::Timeout),
                Ok(None) => Err(NodeError::Exited),
                Ok(Some(Err(e))) => Err(e.into()),
                Ok(Some(Ok(f))) if f["type"] == expect => Ok(f),
                Ok(Some(Ok(f))) => Err(NodeError::Protocol(format!(
                    "expected {expect}, got {}",
                    f["type"]
                ))),
            },
        };
        if out.as_ref().is_err_and(NodeError::poisons) {
            self.kill().await;
        }
        out
    }

    /// Serves the worker's frames until the result of the live invocation arrives.
    async fn serve(&mut self, host: &dyn NodeHost) -> Result<Value, NodeError> {
        let Self {
            stdin, frames, inv, ..
        } = self;
        let mut in_flight: FuturesUnordered<Served<'_>> = FuturesUnordered::new();
        loop {
            tokio::select! {
                // While `MAX_IN_FLIGHT` callbacks are unanswered no frame is read (a result or a
                // log line waits behind them), so an action cannot pile up callbacks and their
                // arguments in the engine.
                got = frames.recv(), if in_flight.len() < MAX_IN_FLIGHT => {
                    let frame = match got {
                        None => return Err(NodeError::Exited),
                        Some(Err(e)) => return Err(e.into()),
                        Some(Ok(f)) => f,
                    };
                    // Every frame says which invocation it belongs to, and only the live one counts.
                    if inv.accept(frame["id"].as_str().unwrap_or("")) == Accept::Refused {
                        if frame["type"] == "call" {
                            let reply = reply_frame(frame["seq"].as_u64(), Err("the invocation is over".into()));
                            write_frame(stdin, &reply).await?;
                        }
                        continue;
                    }
                    match frame["type"].as_str().unwrap_or("") {
                        "log" => {
                            host.log(frame["level"].as_str().unwrap_or("log"), frame["message"].as_str().unwrap_or(""));
                        }
                        "call" => {
                            let seq = frame["seq"].as_u64();
                            let payload = &frame["payload"];
                            match (Op::parse(frame["op"].as_str().unwrap_or("")), payload["name"].as_str()) {
                                // `auth` names nothing: it asks about the invocation itself.
                                (Some(Op::Auth), _) if seq.is_some() => {
                                    let answer = host.call(Op::Auth, String::new(), Value::Null);
                                    in_flight.push(Box::pin(async move { (seq, answer.await) }));
                                }
                                (Some(op), Some(name)) if seq.is_some() => {
                                    let (name, args) = (name.to_string(), payload["args"].clone());
                                    // The host is called now, while the frame is being handled: what
                                    // it numbers (a mutation's step) follows the order of the frames,
                                    // whatever order the futures are polled or finish in.
                                    let answer = host.call(op, name, args);
                                    in_flight.push(Box::pin(async move { (seq, answer.await) }));
                                }
                                _ => {
                                    let reply = reply_frame(seq, Err("malformed callback".into()));
                                    write_frame(stdin, &reply).await?;
                                }
                            }
                        }
                        "result" => {
                            // Callbacks still in flight are dropped with `in_flight`, and their replies
                            // with them. Either that or the worker's own report means leftover work.
                            if frame["pending"].as_bool().unwrap_or(true) || !in_flight.is_empty() {
                                inv.mark_recycle();
                            }
                            return if frame["ok"] == true {
                                Ok(frame["value"].clone())
                            } else {
                                Err(NodeError::Handler(error_message(&frame)))
                            };
                        }
                        other => return Err(NodeError::Protocol(format!("unexpected {other:?} frame in an invocation"))),
                    }
                }
                Some((seq, res)) = in_flight.next(), if !in_flight.is_empty() => {
                    match write_frame(stdin, &reply_frame(seq, res)).await {
                        Ok(()) => {}
                        // Nothing was written, so the stream is in step: tell the callback why it
                        // got no result and carry on.
                        Err(FrameError::TooLarge(_)) => {
                            let reply = reply_frame(seq, Err(format!("the result exceeds the {} MiB frame limit", MAX_FRAME_BYTES >> 20)));
                            write_frame(stdin, &reply).await?;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
    }
}

/// A worker that is let go (a dropped call, an evicted idle worker, the pool itself) takes its
/// process group with it, not just the process `kill_on_drop` would end.
impl Drop for NodeWorker {
    fn drop(&mut self) {
        // Also when `dead` is set: that can come from a failed write, with the process group
        // still running. Killing a reaped child is a no-op (`id()` is `None`).
        self.kill_now();
    }
}

fn reply_frame(seq: Option<u64>, res: Result<Value, String>) -> Value {
    match res {
        Ok(value) => json!({"type": "reply", "seq": seq, "ok": true, "value": value}),
        Err(message) => {
            json!({"type": "reply", "seq": seq, "ok": false, "error": {"message": message}})
        }
    }
}

fn error_message(frame: &Value) -> String {
    frame["error"]["message"]
        .as_str()
        .unwrap_or("unknown error")
        .to_string()
}

fn log_stderr(line: &[u8], truncated: bool) {
    let text = String::from_utf8_lossy(line);
    eprintln!(
        "vitral: node worker: {text}{}",
        if truncated { "… (truncated)" } else { "" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// The real-process tests need `node`; without it they say so and pass.
    fn have_node() -> bool {
        let ok = resolve_node_from_env(None).is_ok();
        if !ok {
            eprintln!("skipping: `node` is not on PATH");
        }
        ok
    }

    fn cfg() -> NodeConfig {
        NodeConfig {
            mode: Mode::SpawnUnsafe,
            workers: 1,
            egress: super::super::config::Egress::Direct,
            node_bin: None,
        }
    }

    async fn worker_with(artifact: &str) -> NodeWorker {
        let mut w = NodeWorker::spawn(&cfg(), None).await.expect("spawn");
        w.load(artifact, "test-artifact").await.expect("load");
        w
    }

    fn soon(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    /// What a host answers `auth` with when the test does not care who is calling.
    fn nobody() -> Value {
        json!({"kind": "system", "identity": null, "server": null})
    }

    #[derive(Default)]
    struct TestHost {
        calls: Mutex<Vec<(Op, String, Value)>>,
        logs: Mutex<Vec<(String, String)>>,
        /// The answer to `auth`; `nobody()` when unset. Not recorded in `calls`.
        who: Mutex<Option<Value>>,
    }

    impl NodeHost for TestHost {
        fn call(&self, op: Op, name: String, args: Value) -> BoxFuture<'_, Result<Value, String>> {
            Box::pin(async move {
                if op == Op::Auth {
                    return Ok(self.who.lock().unwrap().clone().unwrap_or_else(nobody));
                }
                self.calls
                    .lock()
                    .unwrap()
                    .push((op, name.clone(), args.clone()));
                match name.as_str() {
                    "fail" => Err("denied".into()),
                    "huge" => Ok(Value::String("h".repeat(17 * 1024 * 1024))),
                    "slow" => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        Ok(Value::Null)
                    }
                    _ => Ok(json!({"op": format!("{op:?}"), "name": name, "args": args})),
                }
            })
        }
        fn log(&self, level: &str, message: &str) {
            self.logs
                .lock()
                .unwrap()
                .push((level.into(), message.into()));
        }
    }

    const NO_ENV: BTreeMap<String, String> = BTreeMap::new();

    #[test]
    fn the_proxy_variables_are_there_only_in_guarded_mode() {
        let url = "http://127.0.0.1:4455";
        let guarded: BTreeMap<_, _> = egress_env(Egress::Guarded, Some(url))
            .unwrap()
            .into_iter()
            .collect();
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            assert_eq!(guarded[name], url, "{name}");
        }
        // Empty, not unset: loopback must not be skipped by the client.
        assert_eq!(guarded["NO_PROXY"], "");
        assert_eq!(guarded["no_proxy"], "");
        assert_eq!(guarded["NODE_USE_ENV_PROXY"], "1");
        assert_eq!(guarded.len(), 7, "nothing else is added: {guarded:?}");
        // Direct keeps the cleared environment as it was, with or without a proxy around.
        assert!(egress_env(Egress::Direct, None).unwrap().is_empty());
        assert!(egress_env(Egress::Direct, Some(url)).unwrap().is_empty());
        // Guarded never falls back to direct by itself.
        assert!(matches!(
            egress_env(Egress::Guarded, None),
            Err(NodeError::Unavailable(_))
        ));
    }

    #[test]
    fn worker_source_fits_in_one_argument() {
        assert!(
            WORKER_SOURCE.len() < 100 * 1024,
            "node -e takes at most 128 KiB in one argument"
        );
    }

    #[tokio::test]
    async fn off_and_sidecar_do_not_spawn() {
        let mut c = cfg();
        c.mode = Mode::Off;
        assert!(matches!(
            NodeWorker::spawn(&c, None).await,
            Err(NodeError::Unavailable(_))
        ));
        c.mode = Mode::Sidecar;
        let Err(NodeError::Unavailable(m)) = NodeWorker::spawn(&c, None).await else {
            panic!("expected Unavailable")
        };
        assert!(m.contains("not implemented"));
    }

    #[tokio::test]
    async fn load_analyze_invoke() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"
            export const hello = { handler: async (ctx, args) => ({ hi: args.who }), access: "public", args: {} };
            export const sync = { handler: () => 42 };
            export const nothing = { handler: () => {} };
            export const notAnAction = { handler: "no" };
            export const value = 3;
            "#,
        )
        .await;
        let mut actions = w.analyze().await.unwrap();
        actions.sort_by(|a, b| a.name.cmp(&b.name));
        let declared = |name: &str, access: Value| Declared {
            name: name.to_string(),
            access,
            args: json!({}),
            returns: Value::Null,
        };
        assert_eq!(
            actions,
            vec![
                declared("hello", json!("public")),
                declared("nothing", Value::Null),
                declared("sync", Value::Null),
            ]
        );
        let host = TestHost::default();
        let out = w
            .invoke(
                "hello",
                &json!({"who": "you"}),
                &NO_ENV,
                soon(10_000),
                &host,
            )
            .await
            .unwrap();
        assert_eq!(out, json!({"hi": "you"}));
        assert_eq!(
            w.invoke("sync", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!(42)
        );
        assert_eq!(
            w.invoke("nothing", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            Value::Null
        );
        // Clean invocations leave nothing behind: the worker's own pipes are not leftover work.
        assert!(!w.should_recycle());
        assert_eq!(w.served(), 3);
        assert!(matches!(
            w.invoke("missing", &json!({}), &NO_ENV, soon(10_000), &host).await,
            Err(NodeError::Handler(m)) if m.contains("no action named")
        ));
        assert!(matches!(
            w.invoke("notAnAction", &json!({}), &NO_ENV, soon(10_000), &host)
                .await,
            Err(NodeError::Handler(_))
        ));
        assert!(!w.is_dead());
    }

    #[tokio::test]
    async fn a_bad_artifact_does_not_load() {
        if !have_node() {
            return;
        }
        let mut w = NodeWorker::spawn(&cfg(), None).await.unwrap();
        let err = w.load("export const = ;", "bad").await.unwrap_err();
        assert!(matches!(err, NodeError::Load(_)), "{err}");
        let mut w = NodeWorker::spawn(&cfg(), None).await.unwrap();
        let err = w
            .load("throw new Error('boom at import')", "throws")
            .await
            .unwrap_err();
        assert!(matches!(err, NodeError::Load(m) if m.contains("boom at import")));
        // Nothing loaded: nothing to invoke.
        let host = TestHost::default();
        assert!(
            w.invoke("x", &json!({}), &NO_ENV, soon(1000), &host)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_throwing_handler_is_ok_false_with_its_message() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"
            export const boom = { handler: async () => { throw new Error("it broke"); } };
            export const reject = { handler: () => Promise.reject("plain string") };
            export const fine = { handler: () => "still here" };
            "#,
        )
        .await;
        let host = TestHost::default();
        assert!(
            matches!(w.invoke("boom", &json!({}), &NO_ENV, soon(10_000), &host).await, Err(NodeError::Handler(m)) if m == "it broke")
        );
        assert!(
            matches!(w.invoke("reject", &json!({}), &NO_ENV, soon(10_000), &host).await, Err(NodeError::Handler(m)) if m == "plain string")
        );
        // A throw is the action's own failure: the worker serves the next call.
        assert!(!w.should_recycle());
        assert_eq!(
            w.invoke("fine", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("still here")
        );
    }

    #[tokio::test]
    async fn callbacks_round_trip_through_the_host() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"
            export const flow = { handler: async (ctx, args) => {
              const q = await ctx.runQuery("things:list", { n: args.n });
              const m = await ctx.runMutation("things:add", { v: 1 });
              const [a, b] = await Promise.all([ctx.runAction("other:act", {}), ctx.runQuery("things:one")]);
              const denied = await ctx.runMutation("fail", {}).catch((e) => e.message);
              return { q, m, a, b, denied, hasFetch: typeof ctx.fetch };
            } };
            "#,
        )
        .await;
        let host = TestHost::default();
        let out = w
            .invoke("flow", &json!({"n": 5}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(
            out["q"],
            json!({"op": "Query", "name": "things:list", "args": {"n": 5}})
        );
        assert_eq!(out["m"]["op"], "Mutation");
        assert_eq!(out["a"]["op"], "Action");
        assert_eq!(
            out["b"]["args"],
            json!({}),
            "missing args are an empty object"
        );
        assert_eq!(out["denied"], "denied");
        assert_eq!(
            out["hasFetch"], "undefined",
            "Node actions use the real fetch, not ctx.fetch"
        );
        assert_eq!(host.calls.lock().unwrap().len(), 5);
        assert!(!w.should_recycle());
    }

    /// A host that numbers each call in `call` itself, as a mutation's step is, and answers with
    /// the number. Number 0 is answered only after every other call has been, so the order the
    /// futures finish in is the reverse of the order they were made in.
    #[derive(Default)]
    struct Numbering {
        next: AtomicUsize,
        answered: AtomicUsize,
        /// `(step, the `i` the action sent)`, in the order `call` ran.
        seen: Mutex<Vec<(usize, u64)>>,
        total: usize,
    }

    impl NodeHost for Numbering {
        fn call(&self, op: Op, _: String, args: Value) -> BoxFuture<'_, Result<Value, String>> {
            if op == Op::Auth {
                return Box::pin(async { Ok(nobody()) });
            }
            let step = self.next.fetch_add(1, AtomicOrdering::SeqCst);
            self.seen
                .lock()
                .unwrap()
                .push((step, args["i"].as_u64().unwrap()));
            Box::pin(async move {
                while step == 0 && self.answered.load(AtomicOrdering::SeqCst) < self.total - 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                if step != 0 {
                    // Later ones finish in reverse order, too.
                    tokio::time::sleep(Duration::from_millis(5 * (self.total - step) as u64)).await;
                }
                self.answered.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(json!(step))
            })
        }
        fn log(&self, _: &str, _: &str) {}
    }

    #[tokio::test]
    async fn call_order_numbers_the_callbacks_whatever_order_they_finish_in() {
        if !have_node() {
            return;
        }
        let total = 12;
        let host = Numbering {
            total,
            ..Default::default()
        };
        let mut w = worker_with(
            r#"export const many = { handler: (ctx, a) =>
                 Promise.all(Array.from({ length: a.n }, (_, i) => ctx.runMutation("m", { i }))) };"#,
        )
        .await;
        let out = w
            .invoke("many", &json!({"n": total}), &NO_ENV, soon(20_000), &host)
            .await
            .unwrap();
        // The i-th call the action made got step i, and the host saw them in that order.
        let expected: Vec<u64> = (0..total as u64).collect();
        assert_eq!(out, json!(expected));
        let seen = host.seen.lock().unwrap().clone();
        assert_eq!(seen, (0..total).map(|i| (i, i as u64)).collect::<Vec<_>>());
        assert!(!w.should_recycle());
    }

    /// Counts the callbacks being answered at once.
    #[derive(Default)]
    struct Counting {
        now: AtomicUsize,
        most: AtomicUsize,
    }

    impl NodeHost for Counting {
        fn call(&self, op: Op, _: String, _: Value) -> BoxFuture<'_, Result<Value, String>> {
            if op == Op::Auth {
                return Box::pin(async { Ok(nobody()) });
            }
            let now = self.now.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.most.fetch_max(now, AtomicOrdering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                self.now.fetch_sub(1, AtomicOrdering::SeqCst);
                Ok(Value::Null)
            })
        }
        fn log(&self, _: &str, _: &str) {}
    }

    #[tokio::test]
    async fn at_most_sixteen_callbacks_are_in_flight_and_all_are_answered() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const burst = { handler: async (ctx) => {
                 const all = await Promise.all(Array.from({ length: 40 }, () => ctx.runMutation("m", {})));
                 return all.length;
               } };"#,
        )
        .await;
        let host = Counting::default();
        let out = w
            .invoke("burst", &json!({}), &NO_ENV, soon(20_000), &host)
            .await
            .unwrap();
        assert_eq!(out, json!(40));
        assert_eq!(host.most.load(AtomicOrdering::SeqCst), MAX_IN_FLIGHT);
        assert!(!w.should_recycle());
    }

    #[tokio::test]
    async fn a_callback_left_in_flight_recycles_the_worker() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const leave = { handler: async (ctx) => { ctx.runQuery("slow", {}).catch(() => {}); return "gone"; } };"#,
        )
        .await;
        let host = TestHost::default();
        assert_eq!(
            w.invoke("leave", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("gone")
        );
        assert!(
            w.should_recycle(),
            "an unanswered callback is leftover work"
        );
    }

    #[tokio::test]
    async fn a_stale_callback_is_refused_and_the_worker_is_recycled() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"
            export const late = { handler: async (ctx) => {
              setTimeout(() => ctx.runMutation("m:late", { as: "someone else" }).catch(() => {}), 50);
              return "returned";
            } };
            export const next = { handler: async () => "next caller" };
            "#,
        )
        .await;
        let host = TestHost::default();
        assert_eq!(
            w.invoke("late", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("returned")
        );
        assert!(w.should_recycle(), "the live timer is reported as pending");
        // The 50 ms timer fires in the worker; poll rather than guess how long a slow runner takes.
        let give_up = std::time::Instant::now() + Duration::from_secs(10);
        while w.refused() < 1 && std::time::Instant::now() < give_up {
            w.refuse_stale().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(w.refused(), 1);
        assert!(
            host.calls.lock().unwrap().is_empty(),
            "the stale callback never reached the host"
        );
        // Even on a worker that is used again, the late call cannot be taken for the next caller.
        assert_eq!(
            w.invoke("next", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("next caller")
        );
        assert!(host.calls.lock().unwrap().is_empty());
        assert!(w.should_recycle());
    }

    #[tokio::test]
    async fn a_callback_that_arrives_during_the_next_invocation_is_refused() {
        if !have_node() {
            return;
        }
        // The stale callback lands while another invocation is live on the same worker.
        let mut w = worker_with(
            r#"
            export const late = { handler: async (ctx) => {
              setTimeout(() => ctx.runMutation("m:late", {}).catch(() => {}), 100);
              return 1;
            } };
            export const wait = { handler: async (ctx) => {
              await new Promise((r) => setTimeout(r, 300));
              return ctx.runQuery("q:mine", {});
            } };
            "#,
        )
        .await;
        let host = TestHost::default();
        w.invoke("late", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        let out = w
            .invoke("wait", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(out["name"], "q:mine");
        let calls = host.calls.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "only the live invocation's own callback was served"
        );
        drop(calls);
        assert_eq!(w.refused(), 1);
        assert!(w.should_recycle());
    }

    #[tokio::test]
    async fn ctx_auth_is_what_the_host_holds_for_each_invocation() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"
            export const who = { handler: async (ctx) => {
              const identity = await ctx.auth.getUserIdentity();
              // A copy: changing it changes nothing for the next read.
              if (identity !== null) identity.tokenIdentifier = "changed";
              const again = await ctx.auth.getUserIdentity();
              globalThis.kept = ctx;
              return {
                kind: ctx.auth.kind,
                identity: again,
                server: ctx.auth.serverKey(),
                frozen: Object.isFrozen(ctx.auth) && Object.isFrozen(ctx),
                keys: Object.keys(ctx.auth).sort(),
                env: Object.keys(process.env).filter((k) => /identity|token|user/i.test(k)),
              };
            } };
            // A ctx kept from an earlier invocation still reads what it was built with, and nothing
            // of the current caller.
            export const old = { handler: async () => ({
              kind: globalThis.kept.auth.kind,
              identity: await globalThis.kept.auth.getUserIdentity(),
            }) };
            "#,
        )
        .await;
        let host = TestHost::default();
        let user = json!({"tokenIdentifier": "t|u1", "subject": "u1", "email": "a@example.com"});
        *host.who.lock().unwrap() = Some(json!({"kind": "user", "identity": user, "server": null}));
        let out = w
            .invoke("who", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(
            (
                &out["kind"],
                &out["identity"],
                &out["server"],
                &out["frozen"]
            ),
            (&json!("user"), &user, &Value::Null, &json!(true))
        );
        assert_eq!(out["keys"], json!(["getUserIdentity", "kind", "serverKey"]));
        assert_eq!(
            out["env"],
            json!([]),
            "nothing about the caller is in the environment"
        );

        // The next caller on the same worker is someone else.
        *host.who.lock().unwrap() =
            Some(json!({"kind": "server", "identity": null, "server": {"tenantId": "acme"}}));
        let out = w
            .invoke("who", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(
            (&out["kind"], &out["identity"], &out["server"]),
            (&json!("server"), &Value::Null, &json!({"tenantId": "acme"}))
        );
        // The first call's ctx kept its own caller; it did not become the second's.
        *host.who.lock().unwrap() =
            Some(json!({"kind": "anonymous", "identity": null, "server": null}));
        let out = w
            .invoke("old", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(out, json!({"kind": "server", "identity": null}));
        assert!(
            host.calls.lock().unwrap().is_empty(),
            "auth is not a query, mutation or action"
        );
        assert!(!w.should_recycle());
    }

    #[tokio::test]
    async fn the_caller_of_a_job_has_no_identity() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const me = { handler: async (ctx) => [ctx.auth.kind, await ctx.auth.getUserIdentity(), ctx.auth.serverKey()] };"#,
        )
        .await;
        let host = TestHost::default();
        let out = w
            .invoke("me", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(out, json!(["system", null, null]));
    }

    #[tokio::test]
    async fn a_stale_query_action_or_auth_frame_never_reaches_the_host() {
        if !have_node() {
            return;
        }
        // The first two use the ctx of the invocation that has ended (its real, revoked id). The
        // third is a hand-made `auth` frame with an id that is not live: from the engine's side it is
        // the same, and a ctx has no way to send it by itself.
        let mut w = worker_with(
            r#"
            import fs from "node:fs";
            const frame = (value) => {
              const body = Buffer.from(JSON.stringify(value));
              const head = Buffer.alloc(4);
              head.writeUInt32BE(body.length);
              return Buffer.concat([head, body]);
            };
            export const late = { handler: async (ctx) => {
              setTimeout(() => ctx.runQuery("q:late", {}).catch(() => {}), 40);
              setTimeout(() => ctx.runAction("a:late", {}).catch(() => {}), 80);
              setTimeout(() => fs.writeSync(1, frame({ type: "call", id: "0".repeat(32), seq: 9999, op: "auth", payload: {} })), 120);
              return "returned";
            } };
            export const next = { handler: async () => "next caller" };
            "#,
        )
        .await;
        let host = TestHost::default();
        *host.who.lock().unwrap() =
            Some(json!({"kind": "user", "identity": {"tokenIdentifier": "t|u1"}, "server": null}));
        w.invoke("late", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        let give_up = std::time::Instant::now() + Duration::from_secs(10);
        while w.refused() < 3 && std::time::Instant::now() < give_up {
            w.refuse_stale().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(w.refused(), 3);
        assert!(host.calls.lock().unwrap().is_empty());
        assert!(w.should_recycle());
        // Nor can they be taken for a later caller's.
        assert_eq!(
            w.invoke("next", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("next caller")
        );
        assert!(host.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_stale_auth_frame_with_a_live_id_that_has_ended_is_refused() {
        if !have_node() {
            return;
        }
        // The handler learns its own invocation's id from the first frame its ctx sends (a probe
        // query), and sends an `auth` frame with it after the invocation has returned. That is the
        // id the engine did accept a moment before: only its being over makes it stale.
        let mut w = worker_with(
            r#"
            import fs from "node:fs";
            const frame = (value) => {
              const body = Buffer.from(JSON.stringify(value));
              const head = Buffer.alloc(4);
              head.writeUInt32BE(body.length);
              return Buffer.concat([head, body]);
            };
            export const late = { handler: async (ctx) => {
              let id = null;
              const write = process.stdout._write;
              process.stdout._write = function (chunk, encoding, done) {
                const found = /"id":"([^"]+)"/.exec(Buffer.from(chunk).toString("latin1"));
                if (found) id = found[1];
                return write.call(this, chunk, encoding, done);
              };
              await ctx.runQuery("q:probe", {});
              process.stdout._write = write;
              if (id === null) throw new Error("the probe's id was not seen");
              setTimeout(() => fs.writeSync(1, frame({ type: "call", id, seq: 9999, op: "auth", payload: {} })), 40);
              return "returned";
            } };
            export const next = { handler: async () => "next caller" };
            "#,
        )
        .await;
        let host = TestHost::default();
        *host.who.lock().unwrap() =
            Some(json!({"kind": "user", "identity": {"tokenIdentifier": "t|u1"}, "server": null}));
        assert_eq!(
            w.invoke("late", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("returned")
        );
        let give_up = std::time::Instant::now() + Duration::from_secs(10);
        while w.refused() < 1 && std::time::Instant::now() < give_up {
            w.refuse_stale().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(w.refused(), 1);
        // The probe is the only call the host saw: nothing answered the late `auth`.
        assert_eq!(host.calls.lock().unwrap().len(), 1);
        assert!(w.should_recycle());
        assert_eq!(
            w.invoke("next", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("next caller")
        );
        assert_eq!(host.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_auth_answer_that_is_not_an_object_fails_the_invocation_at_once() {
        if !have_node() {
            return;
        }
        let mut w =
            worker_with(r#"export const run = { handler: (ctx) => ctx.runQuery("q:never", {}) };"#)
                .await;
        let host = TestHost::default();
        for bad in [Value::Null, json!([]), json!("user")] {
            *host.who.lock().unwrap() = Some(bad);
            let err = w
                .invoke("run", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap_err();
            let NodeError::Handler(message) = err else {
                panic!("expected the handler's error, got {err}")
            };
            assert!(message.contains("not an object"), "{message}");
        }
        // The handler never ran: nothing reached the host, and the worker is still good.
        assert!(host.calls.lock().unwrap().is_empty());
        assert!(!w.should_recycle());
    }

    #[tokio::test]
    async fn the_deadline_kills_a_busy_loop() {
        if !have_node() {
            return;
        }
        let mut w =
            worker_with(r#"export const spin = { handler: () => { while (true) {} } };"#).await;
        let host = TestHost::default();
        let started = std::time::Instant::now();
        let err = w
            .invoke("spin", &json!({}), &NO_ENV, soon(300), &host)
            .await
            .unwrap_err();
        assert!(matches!(err, NodeError::Timeout), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(w.is_dead() && w.should_recycle());
        assert!(matches!(
            w.invoke("spin", &json!({}), &NO_ENV, soon(300), &host)
                .await,
            Err(NodeError::Exited)
        ));
    }

    #[tokio::test]
    async fn the_worker_sees_only_the_env_it_is_sent() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const env = { handler: () => ({
              sent: process.env.APP_KEY ?? null,
              keys: Object.keys(process.env).sort(),
            }) };"#,
        )
        .await;
        let host = TestHost::default();
        let mut env = BTreeMap::new();
        env.insert("APP_KEY".to_string(), "from-invoke".to_string());
        let out = w
            .invoke("env", &json!({}), &env, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(out, json!({"sent": "from-invoke", "keys": ["APP_KEY"]}));
        // The next call gets its own variables, not the previous call's.
        let out = w
            .invoke("env", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(out, json!({"sent": null, "keys": []}));
    }

    #[tokio::test]
    async fn console_output_becomes_log_frames_and_framing_survives() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const chatty = { handler: async () => {
              console.log("hello", { a: 1 }, 7);
              console.info("info line");
              console.warn("warn line");
              console.error(new Error("an error").message);
              console.debug("debug line");
              process.stdout.write("raw stdout\n");
              console.log("x".repeat(200000));
              console.log("multi\nline");
              return "ok";
            } };"#,
        )
        .await;
        let host = TestHost::default();
        assert_eq!(
            w.invoke("chatty", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("ok")
        );
        {
            let logs = host.logs.lock().unwrap();
            let levels: Vec<&str> = logs.iter().map(|(l, _)| l.as_str()).collect();
            assert_eq!(
                levels,
                ["log", "info", "warn", "error", "debug", "log", "log", "log"]
            );
            assert_eq!(logs[0].1, "hello { a: 1 } 7");
            assert_eq!(logs[5].1, "raw stdout");
            assert_eq!(logs[6].1.len(), 200000);
            assert_eq!(logs[7].1, "multi\nline");
        }
        assert!(!w.should_recycle());
        // Still in sync after all of it.
        assert!(
            w.invoke("chatty", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn node_built_ins_import_from_an_artifact() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"
            import { readFileSync } from "node:fs";
            import net from "node:net";
            import { createRequire } from "node:module";
            import crypto from "node:crypto";
            const require = createRequire(import.meta.url);
            export const builtins = { handler: () => ({
              fs: typeof readFileSync,
              net: typeof net.connect,
              require: typeof require("node:os").hostname,
              crypto: crypto.createHash("sha256").update("a").digest("hex").length,
              url: import.meta.url.startsWith("file://"),
              fetch: typeof fetch,
            }) };
            "#,
        )
        .await;
        let host = TestHost::default();
        let out = w
            .invoke("builtins", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap();
        assert_eq!(
            out,
            json!({"fs": "function", "net": "function", "require": "function", "crypto": 64, "url": true, "fetch": "function"})
        );
    }

    #[tokio::test]
    async fn an_unawaited_rejection_recycles_instead_of_crashing() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const oops = { handler: () => { Promise.reject(new Error("nobody awaits me")); return "returned"; } };"#,
        )
        .await;
        let host = TestHost::default();
        assert_eq!(
            w.invoke("oops", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!("returned")
        );
        assert!(w.should_recycle());
        assert!(!w.is_dead());
    }

    #[tokio::test]
    async fn an_oversize_result_is_an_error_not_a_broken_pipe() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const big = { handler: () => "a".repeat(20 * 1024 * 1024) };
               export const ok = { handler: () => 1 };"#,
        )
        .await;
        let host = TestHost::default();
        let err = w
            .invoke("big", &json!({}), &NO_ENV, soon(20_000), &host)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, NodeError::Handler(m) if m.contains("limit")),
            "{err}"
        );
        assert_eq!(
            w.invoke("ok", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!(1)
        );
        // And a request too large for the engine to send is refused before it reaches the worker.
        let huge = Value::String("b".repeat(17 * 1024 * 1024));
        let err = w
            .invoke("ok", &huge, &NO_ENV, soon(20_000), &host)
            .await
            .unwrap_err();
        assert!(
            matches!(err, NodeError::Frame(FrameError::TooLarge(_))),
            "{err}"
        );
        assert!(!w.is_dead());
        assert_eq!(
            w.invoke("ok", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!(1)
        );
    }

    #[tokio::test]
    async fn the_worker_runs_the_node_from_the_engines_path() {
        if !have_node() {
            return;
        }
        // Looked up by the OS from this process's PATH, independently of the engine's resolver.
        let out = std::process::Command::new("node")
            .arg("--version")
            .output()
            .expect("node --version");
        let expected = String::from_utf8(out.stdout).unwrap().trim().to_string();
        let mut w =
            worker_with(r#"export const version = { handler: () => process.version };"#).await;
        let host = TestHost::default();
        assert_eq!(
            w.invoke("version", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!(expected)
        );
    }

    #[tokio::test]
    async fn a_node_that_is_not_there_is_a_spawn_error() {
        let mut c = cfg();
        c.node_bin = Some("/nonexistent/vitral-test/node".into());
        let Err(NodeError::Spawn(m)) = NodeWorker::spawn(&c, None).await else {
            panic!("expected Spawn")
        };
        assert!(m.contains("VITRAL_NODE_BIN"), "{m}");
    }

    #[tokio::test]
    async fn an_oversize_host_reply_is_an_error_for_that_callback_only() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const big = { handler: async (ctx) => {
                 const err = await ctx.runQuery("huge", {}).then(() => null, (e) => e.message);
                 const after = await ctx.runQuery("small", {});
                 return { err, after: after.name };
               } };
               export const ok = { handler: () => 1 };"#,
        )
        .await;
        let host = TestHost::default();
        let out = w
            .invoke("big", &json!({}), &NO_ENV, soon(20_000), &host)
            .await
            .unwrap();
        assert!(
            out["err"]
                .as_str()
                .is_some_and(|m| m.contains("16 MiB frame limit")),
            "{out}"
        );
        assert_eq!(out["after"], "small", "the invocation went on");
        assert!(!w.is_dead() && !w.should_recycle());
        assert_eq!(
            w.invoke("ok", &json!({}), &NO_ENV, soon(10_000), &host)
                .await
                .unwrap(),
            json!(1)
        );
    }

    #[tokio::test]
    async fn an_oversize_frame_from_the_worker_poisons_it() {
        if !have_node() {
            return;
        }
        // Raw bytes on fd 1: a length header far over the limit.
        let mut w = worker_with(
            r#"import fs from "node:fs";
               export const hostile = { handler: () => { fs.writeSync(1, Buffer.from([255, 255, 255, 255])); return new Promise(() => {}); } };"#,
        )
        .await;
        let host = TestHost::default();
        let err = w
            .invoke("hostile", &json!({}), &NO_ENV, soon(10_000), &host)
            .await
            .unwrap_err();
        assert!(
            matches!(err, NodeError::Frame(FrameError::TooLarge(_))),
            "{err}"
        );
        assert!(w.is_dead() && w.should_recycle());
    }

    #[tokio::test]
    async fn a_cancelled_invoke_leaves_the_worker_marked() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(
            r#"export const wait = { handler: () => new Promise((r) => setTimeout(r, 5000)) };"#,
        )
        .await;
        let host = TestHost::default();
        // The caller gives up: the future is dropped mid-invocation.
        let cancelled = timeout(
            Duration::from_millis(200),
            w.invoke("wait", &json!({}), &NO_ENV, soon(10_000), &host),
        )
        .await;
        assert!(cancelled.is_err());
        assert!(w.should_recycle(), "the worker is still running that call");
    }

    #[tokio::test]
    async fn a_second_invoke_while_one_is_live_is_a_protocol_error() {
        if !have_node() {
            return;
        }
        let mut w = worker_with(r#"export const slow = { handler: () => new Promise((r) => setTimeout(() => r(1), 500)) };"#).await;
        let invoke =
            |id: &str| json!({"type": "invoke", "id": id, "name": "slow", "args": {}, "env": {}});
        write_frame(&mut w.stdin, &invoke("one")).await.unwrap();
        write_frame(&mut w.stdin, &invoke("two")).await.unwrap();
        // The worker exits instead of running two at once; the stream ends with no result.
        let ended = timeout(Duration::from_secs(5), async {
            while let Some(f) = w.frames.recv().await {
                assert_ne!(
                    f.as_ref().map(|f| f["type"].clone()).unwrap_or_default(),
                    "result"
                );
            }
        })
        .await;
        assert!(ended.is_ok(), "the worker should have exited");
    }
}
