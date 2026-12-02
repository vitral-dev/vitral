//! Node actions: the foundation for files that start with `"use node"`.
//!
//! Their actions run in a separate Node.js process, not in V8, so npm SDKs that need Node's
//! built-ins work. This module holds the protocol and the engine-side handle of one worker. Nothing
//! here is wired into action dispatch yet, and with `VITRAL_NODE` unset the engine never starts
//! Node. See docs/node-actions.md.

pub mod config;
pub mod frame;
pub mod invocation;
pub mod resolve;
pub mod worker;
