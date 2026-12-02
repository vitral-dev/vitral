//! The engine's side of a Node invocation: what `ctx.runMutation`, `ctx.runQuery`, `ctx.runAction`,
//! `ctx.auth` and `console.*` in a Node action turn into. `actions::run_node` builds one per call.
//!
//! The host is the invocation context. It holds who is calling (the identity the engine got with
//! the call; none of it goes into the worker's environment) and the functions that reach the
//! engine as that caller. The worker only asks over the callback channel, and the worker channel
//! hands the host a frame only if it carries the live invocation id (`invocation`), so a callback
//! that outlives its invocation finds neither the caller nor anything to run.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::frame::FrameError;
use super::worker::{NodeError, NodeHost, Op};
use crate::isolate::{BUSY, CallFail, TIMED_OUT};
use crate::logs::{Level, Sink};

/// Runs mutation step `n` of the invocation. `actions::run_node` supplies it, so the step key,
/// the replayed effect and the tenant's permits are the ones `actions::run` uses.
pub type MutationStep<'a> =
    Box<dyn Fn(i64, String, Value) -> BoxFuture<'a, Result<Value, String>> + Send + Sync + 'a>;

/// Runs a query or an action called by name with its arguments. It has no step number: only
/// mutations are journaled, and a Node action runs once.
pub type Call<'a> =
    Box<dyn Fn(String, Value) -> BoxFuture<'a, Result<Value, String>> + Send + Sync + 'a>;

/// What an invocation reaches in the engine, as its caller. `actions::run_node` builds it.
pub struct Calls<'a> {
    pub mutation: MutationStep<'a>,
    pub query: Call<'a>,
    pub action: Call<'a>,
}

/// How many actions deep `ctx.runAction` can go: the call a client or a job makes is level 0, and
/// an action at this level cannot call another. A Node action holds a worker while it waits for
/// the action it called, so an unbounded chain would use up the pool.
pub const MAX_ACTION_DEPTH: u8 = 4;

/// How many `ctx.runAction` calls one invocation can have open at once. Each holds a Node worker
/// or an isolate until it ends, so a `Promise.all` over many of them could otherwise take a
/// share of the engine no single call should (the worker's own limit on open callbacks is higher).
pub const MAX_OPEN_ACTIONS: usize = 4;

/// An open `ctx.runAction` of the invocation; it counts until it is dropped.
struct OpenAction<'a>(&'a AtomicUsize);

impl Drop for OpenAction<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct ActionHost<'a> {
    calls: Calls<'a>,
    /// What `ctx.auth` shows (`caller_state`), fixed when the invocation starts.
    caller: Value,
    /// How many actions deep this invocation is (0 = called by a client or a job).
    depth: u8,
    /// The next step number. Steps are the idempotency keys of an invocation (`<key>:<n>`), so a
    /// retry that makes the same calls in the same order finds the same effects.
    step: AtomicI64,
    logs: Option<Arc<Sink>>,
    /// A host call answered "server busy". Only then can an action's own "server busy" be the
    /// engine's.
    saw_busy: AtomicBool,
    /// `ctx.runAction` calls that have not finished (`MAX_OPEN_ACTIONS`).
    open_actions: AtomicUsize,
}

impl<'a> ActionHost<'a> {
    /// `identity` is the caller as the engine has it (`None` for a job, a cron or a migration).
    /// `depth` is how many actions deep the invocation is. `logs` is the call's log sink
    /// (`logs::current()`); without one, lines are dropped.
    pub fn new(
        calls: Calls<'a>,
        identity: Option<&Value>,
        depth: u8,
        logs: Option<Arc<Sink>>,
    ) -> Self {
        ActionHost {
            calls,
            caller: caller_state(identity),
            depth,
            step: AtomicI64::new(0),
            logs,
            saw_busy: AtomicBool::new(false),
            open_actions: AtomicUsize::new(0),
        }
    }

    /// The failure class of a finished invocation. The error crossed Node as text, so the class
    /// is kept only where the engine knows it: the pool had no slot in time (`Busy`), or a host
    /// call returned `server busy` and the action let it through unchanged.
    pub fn call_fail(&self, err: NodeError) -> CallFail {
        classify(err, self.saw_busy.load(Ordering::SeqCst))
    }

    /// Runs a host call and notes a `server busy` answer.
    fn track(
        &self,
        run: BoxFuture<'a, Result<Value, String>>,
    ) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let res = run.await;
            if res.as_ref().is_err_and(|m| m == BUSY) {
                self.saw_busy.store(true, Ordering::SeqCst);
            }
            res
        })
    }
}

/// What `ctx.auth` reads, in the shape the strict prelude derives (`__callerState`). `kind` is
/// `user` (a JWT), `server` (a `vtk_` key), `anonymous` (an `httpAction` with no credential) or
/// `system` (a job, a cron, a migration). `identity` is the user's claims, else `null`. `server` is
/// `{tenantId}` for a server key (`null` = a project-wide key), else `null`.
pub fn caller_state(identity: Option<&Value>) -> Value {
    let marker = |key: &str| identity.and_then(|i| i.get(key));
    if let Some(key) = marker("$serverKey") {
        let tenant = key.get("tenantId").cloned().unwrap_or(Value::Null);
        return json!({"kind": "server", "identity": null, "server": {"tenantId": tenant}});
    }
    if marker("$anonymous").is_some() {
        return json!({"kind": "anonymous", "identity": null, "server": null});
    }
    match identity {
        None | Some(Value::Null) => json!({"kind": "system", "identity": null, "server": null}),
        Some(user) => json!({"kind": "user", "identity": user, "server": null}),
    }
}

/// `host_busy`: a host call of this invocation answered `server busy`.
fn classify(err: NodeError, host_busy: bool) -> CallFail {
    match err {
        NodeError::Busy => CallFail::Busy,
        NodeError::Handler(message) if host_busy && message == BUSY => CallFail::Busy,
        // As in the strict tier: the action failed, and that is the caller's.
        NodeError::Handler(message) => CallFail::caller(message),
        NodeError::Timeout => CallFail::caller(TIMED_OUT),
        // The arguments the caller sent do not fit in a frame to the worker.
        NodeError::Frame(e @ FrameError::TooLarge(_)) => CallFail::caller(e.to_string()),
        // The runtime, not the action: the caller sees "internal error".
        other => CallFail::internal(other.to_string()),
    }
}

impl NodeHost for ActionHost<'_> {
    fn call(&self, op: Op, name: String, args: Value) -> BoxFuture<'_, Result<Value, String>> {
        match op {
            Op::Mutation => {
                // The step number is taken here, before anything is awaited. `serve` calls this
                // when it reads the call frame, in the order the frames arrived (it does not wait
                // for the returned future to be polled), so numbers follow the order the action
                // made its calls in (also under `Promise.all`), whichever call finishes first. A
                // retry that makes the same calls in the same order gets the same keys.
                let n = self.step.fetch_add(1, Ordering::SeqCst);
                self.track((self.calls.mutation)(n, name, args))
            }
            // Queries and actions take no step: nothing of them is stored, so nothing is replayed.
            Op::Query => self.track((self.calls.query)(name, args)),
            Op::Action if self.depth >= MAX_ACTION_DEPTH => Box::pin(async {
                Err(format!(
                    "ctx.runAction: actions can call other actions {MAX_ACTION_DEPTH} levels deep at most"
                ))
            }),
            Op::Action => {
                // Counted when the frame is read, like a mutation's step, and until the call
                // ends or its future is dropped.
                let open = self.open_actions.fetch_add(1, Ordering::SeqCst);
                let slot = OpenAction(&self.open_actions);
                if open >= MAX_OPEN_ACTIONS {
                    drop(slot);
                    return Box::pin(async {
                        Err(format!(
                            "ctx.runAction: at most {MAX_OPEN_ACTIONS} actions can run at once in one call"
                        ))
                    });
                }
                let run = self.track((self.calls.action)(name, args));
                Box::pin(async move {
                    let _slot = slot;
                    run.await
                })
            }
            Op::Auth => {
                let caller = self.caller.clone();
                Box::pin(async move { Ok(caller) })
            }
        }
    }

    fn log(&self, level: &str, message: &str) {
        let Some(sink) = &self.logs else { return };
        // The whole line goes to the sink: it masks the variables' values in all of it and only
        // then cuts. Cutting first could split a value, and masking shortens the text, so no
        // window around the cut is safe. A frame is at most 16 MiB, which bounds the cost. The
        // sink also drops what exceeds the call's caps. An unknown level is a plain log line.
        sink.push(
            Level::parse(level).unwrap_or(Level::Log),
            message.to_string(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// What a test host was asked: the op, the step (mutations only), the name and the arguments.
    type Seen = Mutex<Vec<(Op, Option<i64>, String, Value)>>;

    /// The mutation steps among `seen`, as `(step, name)`.
    fn steps(seen: &Seen) -> Vec<(i64, String)> {
        let seen = seen.lock().unwrap();
        seen.iter()
            .filter_map(|(_, step, name, _)| step.map(|n| (n, name.clone())))
            .collect()
    }

    /// A host that records what it is asked and answers each query, mutation and action by name
    /// with `answer`. `identity` and `depth` are those of the invocation.
    fn host_at<'a>(
        seen: &'a Seen,
        answer: impl Fn(&str) -> Result<Value, String> + Send + Sync + 'a,
        identity: Option<&Value>,
        depth: u8,
        logs: Option<Arc<Sink>>,
    ) -> ActionHost<'a> {
        let answer = Arc::new(answer);
        let call = |op: Op| -> Call<'a> {
            let answer = answer.clone();
            Box::new(move |name, args| {
                seen.lock().unwrap().push((op, None, name.clone(), args));
                let res = answer(&name);
                Box::pin(async move { res })
            })
        };
        let mutation_answer = answer.clone();
        let calls = Calls {
            mutation: Box::new(move |n, name, args| {
                seen.lock()
                    .unwrap()
                    .push((Op::Mutation, Some(n), name.clone(), args));
                let res = mutation_answer(&name);
                Box::pin(async move { res })
            }),
            query: call(Op::Query),
            action: call(Op::Action),
        };
        ActionHost::new(calls, identity, depth, logs)
    }

    fn host<'a>(
        seen: &'a Seen,
        answer: impl Fn(&str) -> Result<Value, String> + Send + Sync + 'a,
        logs: Option<Arc<Sink>>,
    ) -> ActionHost<'a> {
        host_at(seen, answer, None, 0, logs)
    }

    #[tokio::test]
    async fn steps_follow_the_order_of_the_calls_not_of_their_completion() {
        let seen = Mutex::new(Vec::new());
        let h = host(&seen, |name| Ok(json!(name)), None);
        let first = h.call(Op::Mutation, "a".into(), json!({}));
        let second = h.call(Op::Mutation, "b".into(), json!({}));
        let third = h.call(Op::Mutation, "c".into(), json!({}));
        // Finish them backwards.
        assert_eq!(third.await.unwrap(), "c");
        assert_eq!(second.await.unwrap(), "b");
        assert_eq!(first.await.unwrap(), "a");
        assert_eq!(
            steps(&seen),
            vec![
                (0, "a".to_string()),
                (1, "b".to_string()),
                (2, "c".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn queries_and_actions_reach_the_engine_by_name_and_take_no_step() {
        let seen = Mutex::new(Vec::new());
        let h = host(&seen, |name| Ok(json!(name)), None);
        h.call(Op::Mutation, "m0".into(), json!({})).await.unwrap();
        let q = h
            .call(Op::Query, "q".into(), json!({"n": 1}))
            .await
            .unwrap();
        let a = h
            .call(Op::Action, "a".into(), json!({"n": 2}))
            .await
            .unwrap();
        h.call(Op::Mutation, "m1".into(), json!({})).await.unwrap();
        assert_eq!((q, a), (json!("q"), json!("a")));
        // The query and the action in between did not use up a step number.
        assert_eq!(
            steps(&seen),
            vec![(0, "m0".to_string()), (1, "m1".to_string())]
        );
        let seen = seen.lock().unwrap();
        assert_eq!(
            (seen[1].0, seen[1].2.as_str(), &seen[1].3),
            (Op::Query, "q", &json!({"n": 1}))
        );
        assert_eq!(
            (seen[2].0, seen[2].2.as_str(), &seen[2].3),
            (Op::Action, "a", &json!({"n": 2}))
        );
    }

    #[tokio::test]
    async fn auth_is_answered_by_the_host_from_the_identity_and_reaches_nothing_else() {
        let seen = Mutex::new(Vec::new());
        let user = json!({"tokenIdentifier": "t|u1", "subject": "u1"});
        let h = host_at(&seen, |_| Ok(Value::Null), Some(&user), 0, None);
        let who = h.call(Op::Auth, String::new(), Value::Null).await.unwrap();
        assert_eq!(
            who,
            json!({"kind": "user", "identity": user, "server": null})
        );
        // The same, every time, and no step or engine call was made for it.
        assert_eq!(
            h.call(Op::Auth, String::new(), Value::Null).await.unwrap(),
            who
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn the_caller_has_the_kind_the_strict_prelude_derives() {
        let user = json!({"tokenIdentifier": "t|u1"});
        let cases = [
            (
                None,
                json!({"kind": "system", "identity": null, "server": null}),
            ),
            (
                Some(Value::Null),
                json!({"kind": "system", "identity": null, "server": null}),
            ),
            (
                Some(user.clone()),
                json!({"kind": "user", "identity": user, "server": null}),
            ),
            (
                Some(json!({"$serverKey": {"tenantId": "acme"}})),
                json!({"kind": "server", "identity": null, "server": {"tenantId": "acme"}}),
            ),
            // A project-wide key has no tenant.
            (
                Some(json!({"$serverKey": {"tenantId": null}})),
                json!({"kind": "server", "identity": null, "server": {"tenantId": null}}),
            ),
            (
                Some(json!({"$serverKey": {}})),
                json!({"kind": "server", "identity": null, "server": {"tenantId": null}}),
            ),
            (
                Some(json!({"$anonymous": true})),
                json!({"kind": "anonymous", "identity": null, "server": null}),
            ),
        ];
        for (identity, want) in cases {
            assert_eq!(caller_state(identity.as_ref()), want, "{identity:?}");
        }
    }

    #[tokio::test]
    async fn run_action_stops_at_the_depth_limit_without_calling_the_engine() {
        let seen = Mutex::new(Vec::new());
        let calls_made = |depth: u8| {
            let seen = &seen;
            async move {
                let h = host_at(seen, |_| Ok(json!("ran")), None, depth, None);
                h.call(Op::Action, "a".into(), json!({})).await
            }
        };
        // A call from a client or a job (level 0) can go as far as the limit allows.
        for depth in 0..MAX_ACTION_DEPTH {
            assert_eq!(calls_made(depth).await.unwrap(), "ran", "depth {depth}");
        }
        let err = calls_made(MAX_ACTION_DEPTH).await.unwrap_err();
        assert!(err.contains("levels deep at most"), "{err}");
        assert_eq!(
            seen.lock().unwrap().len(),
            MAX_ACTION_DEPTH as usize,
            "the refused one never ran"
        );
        // Queries and mutations are not nested actions: the limit is only for `runAction`.
        let h = host_at(&seen, |_| Ok(Value::Null), None, MAX_ACTION_DEPTH, None);
        assert_eq!(
            h.call(Op::Query, "q".into(), json!({})).await.unwrap(),
            Value::Null
        );
        assert_eq!(
            h.call(Op::Mutation, "m".into(), json!({})).await.unwrap(),
            Value::Null
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), MAX_ACTION_DEPTH as usize + 2, "both ran");
        assert_eq!(
            (seen[seen.len() - 2].0, seen[seen.len() - 1].0),
            (Op::Query, Op::Mutation)
        );
    }

    #[tokio::test]
    async fn one_invocation_has_a_few_run_actions_open_at_a_time() {
        let seen = Mutex::new(Vec::new());
        let h = host(&seen, |name| Ok(json!(name)), None);
        // Calls made and not finished yet: the host counts them from the moment it is asked.
        let open: Vec<_> = (0..MAX_OPEN_ACTIONS)
            .map(|n| h.call(Op::Action, format!("a{n}"), json!({})))
            .collect();
        let err = h
            .call(Op::Action, "one too many".into(), json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("at most") && err.contains("at once"), "{err}");
        assert_eq!(
            seen.lock().unwrap().len(),
            MAX_OPEN_ACTIONS,
            "the refused one never reached the engine"
        );
        // Queries and mutations are not counted.
        h.call(Op::Query, "q".into(), json!({})).await.unwrap();
        h.call(Op::Mutation, "m".into(), json!({})).await.unwrap();
        // One finishing, or being dropped, frees its place.
        let mut open = open.into_iter();
        assert_eq!(open.next().unwrap().await.unwrap(), "a0");
        assert_eq!(
            h.call(Op::Action, "again".into(), json!({})).await.unwrap(),
            "again"
        );
        drop(open.next());
        assert_eq!(
            h.call(Op::Action, "after drop".into(), json!({}))
                .await
                .unwrap(),
            "after drop"
        );
        // The refused call took no place: finishing the rest leaves room for a full set again.
        for fut in open {
            fut.await.unwrap();
        }
        let again: Vec<_> = (0..MAX_OPEN_ACTIONS)
            .map(|n| h.call(Op::Action, format!("b{n}"), json!({})))
            .collect();
        for fut in again {
            fut.await.unwrap();
        }
    }

    #[test]
    fn log_levels_are_clamped_and_lines_are_cut() {
        let sink = Arc::new(Sink::default());
        let seen = Mutex::new(Vec::new());
        let h = host(&seen, |_| Ok(Value::Null), Some(sink.clone()));
        h.log("warn", "careful");
        h.log("trace", "unknown levels are plain log lines");
        h.log("log", &"x".repeat(crate::logs::MAX_LINE_BYTES * 2));
        // Far over the limit, and made of multi-byte characters so the cut has to find a boundary.
        h.log("log", &"ñ".repeat(crate::logs::MAX_LINE_BYTES * 4));
        let lines = sink.take();
        assert_eq!(lines[0].level, Level::Warn);
        assert_eq!(lines[1].level, Level::Log);
        assert_eq!(lines[1].text, "unknown levels are plain log lines");
        // Cut at the limit, plus the one-character ellipsis.
        assert!(lines[2].text.len() <= crate::logs::MAX_LINE_BYTES + '…'.len_utf8());
        assert!(lines[2].text.ends_with('…'));
        assert!(lines[3].text.len() <= crate::logs::MAX_LINE_BYTES + '…'.len_utf8());
        assert!(lines[3].text.starts_with('ñ') && lines[3].text.ends_with('…'));
    }

    #[test]
    fn a_value_longer_than_the_line_limit_is_masked_whole_however_often_it_is_logged() {
        use crate::envvars::{Snapshot, compose, install_redaction};
        use std::collections::BTreeMap;
        // Over the line limit, so a cut before masking would leave part of it in clear. Unique to
        // this test: the redaction list is shared by the whole process.
        let secret = "q7Zk".repeat(1500);
        let owner = u64::MAX - 4;
        let snapshot: Snapshot = compose(
            BTreeMap::new(),
            BTreeMap::from([("NODE_HOST_LOG_TEST".to_string(), secret.clone())]),
            1,
        );
        install_redaction(owner, Some(Arc::new(snapshot)));
        let sink = Arc::new(Sink::default());
        let seen = Mutex::new(Vec::new());
        let h = host(&seen, |_| Ok(Value::Null), Some(sink.clone()));
        h.log("log", &secret.repeat(3));
        h.log("log", &format!("a {secret} b {secret} c {secret}"));
        let lines = sink.take();
        install_redaction(owner, None);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text, "[redacted][redacted][redacted]");
        assert_eq!(lines[1].text, "a [redacted] b [redacted] c [redacted]");
        for line in &lines {
            assert!(
                !line.text.contains(&secret[..64]),
                "part of the value was stored"
            );
        }
    }

    #[test]
    fn log_without_a_sink_is_dropped() {
        let seen = Mutex::new(Vec::new());
        host(&seen, |_| Ok(Value::Null), None).log("log", "nobody listens");
    }

    #[tokio::test]
    async fn busy_survives_only_where_the_host_returned_it() {
        let seen = Mutex::new(Vec::new());
        let h = host(
            &seen,
            |name| {
                if name == "busy" {
                    Err(BUSY.to_string())
                } else {
                    Err("denied".into())
                }
            },
            None,
        );
        // An action that throws "server busy" on its own is the caller's failure.
        assert!(matches!(
            h.call_fail(NodeError::Handler(BUSY.into())),
            CallFail::Caller(m) if m == BUSY
        ));
        // A host call that failed another way does not change that.
        let _ = h.call(Op::Mutation, "other".into(), json!({})).await;
        assert!(matches!(
            h.call_fail(NodeError::Handler(BUSY.into())),
            CallFail::Caller(_)
        ));
        // After the host answered "server busy", the action that let it through is Busy.
        let _ = h.call(Op::Mutation, "busy".into(), json!({})).await;
        assert!(matches!(
            h.call_fail(NodeError::Handler(BUSY.into())),
            CallFail::Busy
        ));
        // ... unless the action ended with a message of its own.
        assert!(matches!(
            h.call_fail(NodeError::Handler("payment failed".into())),
            CallFail::Caller(m) if m == "payment failed"
        ));
    }

    #[tokio::test]
    async fn a_busy_query_or_action_is_tracked_like_a_busy_mutation() {
        for op in [Op::Query, Op::Action] {
            let seen = Mutex::new(Vec::new());
            let h = host(&seen, |_| Err(BUSY.to_string()), None);
            assert!(matches!(
                h.call_fail(NodeError::Handler(BUSY.into())),
                CallFail::Caller(_)
            ));
            assert_eq!(h.call(op, "x".into(), json!({})).await.unwrap_err(), BUSY);
            assert!(
                matches!(h.call_fail(NodeError::Handler(BUSY.into())), CallFail::Busy),
                "{op:?}"
            );
        }
        // Another failure of a query does not make a later "server busy" the engine's.
        let seen = Mutex::new(Vec::new());
        let h = host(&seen, |_| Err("no access".into()), None);
        let _ = h.call(Op::Query, "x".into(), json!({})).await;
        assert!(matches!(
            h.call_fail(NodeError::Handler(BUSY.into())),
            CallFail::Caller(_)
        ));
    }

    #[tokio::test]
    async fn a_node_action_calls_the_host_through_the_pool() {
        use crate::node::config::{Egress, Mode, NodeConfig};
        use crate::node::pool::{Artifact, NodePool};
        if crate::node::resolve::resolve_node_from_env(None).is_err() {
            eprintln!("skipping: `node` is not on PATH");
            return;
        }
        let pool = NodePool::from_config(&NodeConfig {
            mode: Mode::SpawnUnsafe,
            workers: 1,
            egress: Egress::Guarded,
            node_bin: None,
        })
        .unwrap();
        let unit = Artifact {
            hash: "host-test".into(),
            source: r#"
                export const two = { handler: async (ctx) => {
                    console.warn("starting");
                    const [a, b] = await Promise.all([ctx.runMutation("first", {}), ctx.runMutation("second", {})]);
                    return [a, b];
                } };
                export const busy = { handler: (ctx) => ctx.runMutation("busy", {}) };
                export const busyQuery = { handler: (ctx) => ctx.runQuery("busy", {}) };
                export const mixed = { handler: async (ctx) => {
                    const q = await ctx.runQuery("q", { n: 1 });
                    const m = await ctx.runMutation("m", {});
                    const a = await ctx.runAction("a", { n: 2 });
                    return [q, m, a];
                } };
                export const whoami = { handler: async (ctx) => ({
                    kind: ctx.auth.kind,
                    identity: await ctx.auth.getUserIdentity(),
                    server: ctx.auth.serverKey(),
                    frozen: Object.isFrozen(ctx.auth),
                }) };
            "#
            .into(),
        };
        let user = json!({"tokenIdentifier": "t|u1", "email": "a@example.com"});
        let run_as = |name: &'static str, identity: Option<Value>, sink: Option<Arc<Sink>>| {
            let pool = &pool;
            let unit = &unit;
            async move {
                let seen = Mutex::new(Vec::new());
                let h = host_at(
                    &seen,
                    |n| {
                        if n == "busy" {
                            Err(BUSY.to_string())
                        } else {
                            Ok(json!(n))
                        }
                    },
                    identity.as_ref(),
                    0,
                    sink,
                );
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                let out = pool
                    .run(unit, 1, name, &json!({}), &Default::default(), deadline, &h)
                    .await
                    .map_err(|e| h.call_fail(e));
                let steps = steps(&seen);
                let all: Vec<_> = seen
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|s| (s.0, s.2.clone(), s.3.clone()))
                    .collect();
                (out, steps, all)
            }
        };
        let run = |name: &'static str, sink: Option<Arc<Sink>>| run_as(name, None, sink);
        let sink = Arc::new(Sink::default());
        let (out, steps, _) = run("two", Some(sink.clone())).await;
        assert_eq!(out.ok(), Some(json!(["first", "second"])));
        assert_eq!(
            steps,
            vec![(0, "first".to_string()), (1, "second".to_string())]
        );
        let lines = sink.take();
        assert_eq!(
            (lines[0].level, lines[0].text.as_str()),
            (Level::Warn, "starting")
        );

        let (out, _, _) = run("busy", None).await;
        assert!(matches!(out, Err(CallFail::Busy)));
        // A query that answers "server busy" is tracked too.
        let (out, steps, _) = run("busyQuery", None).await;
        assert!(matches!(out, Err(CallFail::Busy)));
        assert!(steps.is_empty());

        // Query, mutation and action reach the host by name with their arguments; only the
        // mutation has a step.
        let (out, steps, all) = run("mixed", None).await;
        assert_eq!(out.ok(), Some(json!(["q", "m", "a"])));
        assert_eq!(steps, vec![(0, "m".to_string())]);
        assert_eq!(
            all,
            vec![
                (Op::Query, "q".to_string(), json!({"n": 1})),
                (Op::Mutation, "m".to_string(), json!({})),
                (Op::Action, "a".to_string(), json!({"n": 2})),
            ]
        );

        // ctx.auth: what the host holds for the invocation, for each kind of caller.
        let who = |out: Result<Value, CallFail>| out.ok().expect("whoami ran");
        let (out, _, all) = run_as("whoami", Some(user.clone()), None).await;
        assert_eq!(
            who(out),
            json!({"kind": "user", "identity": user, "server": null, "frozen": true})
        );
        assert!(all.is_empty(), "auth is not a query, mutation or action");
        let (out, _, _) = run_as("whoami", None, None).await;
        assert_eq!(
            who(out),
            json!({"kind": "system", "identity": null, "server": null, "frozen": true})
        );
        let key = json!({"$serverKey": {"tenantId": "acme"}});
        let (out, _, _) = run_as("whoami", Some(key), None).await;
        assert_eq!(
            who(out),
            json!({"kind": "server", "identity": null, "server": {"tenantId": "acme"}, "frozen": true})
        );
        let anon = json!({"$anonymous": true});
        let (out, _, _) = run_as("whoami", Some(anon), None).await;
        assert_eq!(who(out)["kind"], "anonymous");
        assert_eq!(pool.spawned(), 1, "the worker stayed warm across the calls");
    }

    #[test]
    fn errors_map_to_failure_classes() {
        assert!(matches!(classify(NodeError::Busy, false), CallFail::Busy));
        assert!(matches!(
            classify(NodeError::Timeout, false),
            CallFail::Caller(m) if m == TIMED_OUT
        ));
        assert!(matches!(
            classify(NodeError::Handler("x".into()), false),
            CallFail::Caller(_)
        ));
        for engine in [
            NodeError::Unavailable("off".into()),
            NodeError::Spawn("no node".into()),
            NodeError::Load("syntax".into()),
            NodeError::Exited,
            NodeError::Protocol("bad".into()),
        ] {
            assert!(classify(engine, false).is_engine());
        }
        // Arguments too large for a frame are the caller's, not the runtime's.
        assert!(matches!(
            classify(NodeError::Frame(FrameError::TooLarge(1 << 30)), false),
            CallFail::Caller(m) if m.contains("exceeds")
        ));
        assert!(CallFail::Busy.is_engine());
        assert!(!classify(NodeError::Timeout, false).is_engine());
    }
}
