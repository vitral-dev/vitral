//! Node actions: files that start with `"use node"`.
//!
//! Their actions run in a separate Node.js process, not in V8, so npm SDKs that need Node's
//! built-ins work. This module holds the protocol, the engine-side handle of one worker, the pool of
//! warm workers, the host that serves their callbacks and what the engine keeps of the tier
//! (`runtime`). `actions::dispatch` routes a call here (`actions::run_node`); with `VITRAL_NODE`
//! unset the engine never starts Node. See docs/node-actions.md.

pub mod config;
pub mod egress;
pub mod frame;
pub mod host;
pub mod invocation;
pub mod pool;
pub mod resolve;
pub mod runtime;
pub mod worker;
