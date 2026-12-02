//! The engine's side of a Node invocation: what `ctx.runMutation`, `ctx.runQuery`, `ctx.runAction`
//! and `console.*` in a Node action turn into. `actions::run_node` builds one per call.
//!
//! Only `runMutation` and `log` do anything today. A strict action does not read the database
//! either (`an action does not use the database`), and a Node action gets no more than that: the
//! other two ops answer "not supported yet" instead of opening a new capability.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::frame::FrameError;
use super::worker::{NodeError, NodeHost, Op};
use crate::isolate::{BUSY, CallFail, TIMED_OUT};
use crate::logs::{Level, Sink};

/// Runs mutation step `n` of the invocation. `actions::run_node` supplies it, so the step key,
/// the replayed effect and the tenant's permits are the ones `actions::run` uses.
pub type MutationStep<'a> =
    Box<dyn Fn(i64, String, Value) -> BoxFuture<'a, Result<Value, String>> + Send + Sync + 'a>;

pub struct ActionHost<'a> {
    mutation: MutationStep<'a>,
    /// The next step number. Steps are the idempotency keys of an invocation (`<key>:<n>`), so a
    /// retry that makes the same calls in the same order finds the same effects.
    step: AtomicI64,
    logs: Option<Arc<Sink>>,
    /// A host call answered "server busy". Only then can an action's own "server busy" be the
    /// engine's.
    saw_busy: AtomicBool,
}

impl<'a> ActionHost<'a> {
    /// `logs` is the call's log sink (`logs::current()`); without one, lines are dropped.
    pub fn new(mutation: MutationStep<'a>, logs: Option<Arc<Sink>>) -> Self {
        ActionHost {
            mutation,
            step: AtomicI64::new(0),
            logs,
            saw_busy: AtomicBool::new(false),
        }
    }

    /// The failure class of a finished invocation. The error crossed Node as text, so the class
    /// is kept only where the engine knows it: the pool had no slot in time (`Busy`), or a host
    /// call returned `server busy` and the action let it through unchanged.
    pub fn call_fail(&self, err: NodeError) -> CallFail {
        classify(err, self.saw_busy.load(Ordering::SeqCst))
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
                let run = (self.mutation)(n, name, args);
                Box::pin(async move {
                    let res = run.await;
                    if res.as_ref().is_err_and(|m| m == BUSY) {
                        self.saw_busy.store(true, Ordering::SeqCst);
                    }
                    res
                })
            }
            Op::Query => Box::pin(async { Err(not_supported("runQuery")) }),
            Op::Action => Box::pin(async { Err(not_supported("runAction")) }),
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

fn not_supported(call: &str) -> String {
    format!("ctx.{call} is not supported in node actions yet")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// A host whose mutation steps are recorded and answered by `answer`.
    fn host<'a>(
        seen: &'a Mutex<Vec<(i64, String)>>,
        answer: impl Fn(&str) -> Result<Value, String> + Send + Sync + 'a,
        logs: Option<Arc<Sink>>,
    ) -> ActionHost<'a> {
        ActionHost::new(
            Box::new(move |n, name, _args| {
                seen.lock().unwrap().push((n, name.clone()));
                let res = answer(&name);
                Box::pin(async move { res })
            }),
            logs,
        )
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
        let steps: Vec<_> = seen.lock().unwrap().clone();
        assert_eq!(
            steps,
            vec![
                (0, "a".to_string()),
                (1, "b".to_string()),
                (2, "c".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn queries_and_actions_are_not_supported_and_use_no_step() {
        let seen = Mutex::new(Vec::new());
        let h = host(&seen, |_| Ok(Value::Null), None);
        let q = h.call(Op::Query, "q".into(), json!({})).await.unwrap_err();
        assert_eq!(q, "ctx.runQuery is not supported in node actions yet");
        let a = h.call(Op::Action, "a".into(), json!({})).await.unwrap_err();
        assert_eq!(a, "ctx.runAction is not supported in node actions yet");
        h.call(Op::Mutation, "m".into(), json!({})).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(0, "m".to_string())]);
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
                export const query = { handler: (ctx) => ctx.runQuery("q", {}) };
            "#
            .into(),
        };
        let run = |name: &'static str, sink: Option<Arc<Sink>>| {
            let pool = &pool;
            let unit = &unit;
            async move {
                let seen = Mutex::new(Vec::new());
                let h = host(
                    &seen,
                    |n| {
                        if n == "busy" {
                            Err(BUSY.to_string())
                        } else {
                            Ok(json!(n))
                        }
                    },
                    sink,
                );
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                let out = pool
                    .run(unit, 1, name, &json!({}), &Default::default(), deadline, &h)
                    .await
                    .map_err(|e| h.call_fail(e));
                let steps = seen.lock().unwrap().clone();
                (out, steps)
            }
        };
        let sink = Arc::new(Sink::default());
        let (out, steps) = run("two", Some(sink.clone())).await;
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

        let (out, _) = run("busy", None).await;
        assert!(matches!(out, Err(CallFail::Busy)));
        let (out, steps) = run("query", None).await;
        assert!(matches!(out, Err(CallFail::Caller(m)) if m.contains("runQuery is not supported")));
        assert!(steps.is_empty());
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
