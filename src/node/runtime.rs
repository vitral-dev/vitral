//! What the engine holds for the Node tier: the pool of workers, when `VITRAL_NODE` allows one,
//! and the `"use node"` module of the live deploy.
//!
//! `Scenes` carries it (every call already has the scenes), so jobs and the HTTP API reach it
//! without another parameter. With `VITRAL_NODE` unset there is no pool and nothing here starts
//! Node: a Node action fails with `node_runtime_unavailable`, and a deploy that carries a Node
//! module is refused with the same code.

use std::sync::{Arc, RwLock};

use super::config::{Mode, NodeConfig};
use super::pool::{Artifact, NodePool};

/// The code of the deploy refusal and the prefix of the call error.
pub const UNAVAILABLE_CODE: &str = "node_runtime_unavailable";

pub struct NodeRuntime {
    pool: Option<NodePool>,
    /// Why there is no pool (only meaningful without one).
    reason: &'static str,
    /// The live deploy's module. Swapped with the registry (`Scenes::install_js`).
    module: RwLock<Option<Arc<Artifact>>>,
}

impl NodeRuntime {
    /// No Node: `VITRAL_NODE` unset.
    pub fn off() -> Self {
        Self::from_config(&NodeConfig {
            mode: Mode::Off,
            workers: super::config::DEFAULT_WORKERS,
            egress: super::config::Egress::Guarded,
            node_bin: None,
        })
    }

    /// Nothing is started here: workers start on the first call.
    pub fn from_config(cfg: &NodeConfig) -> Self {
        let reason = match cfg.mode {
            Mode::Off => "VITRAL_NODE is not set",
            Mode::Sidecar => "VITRAL_NODE=sidecar is not implemented yet",
            Mode::SpawnUnsafe => "",
        };
        Self {
            pool: NodePool::from_config(cfg),
            reason,
            module: RwLock::new(None),
        }
    }

    /// `VITRAL_NODE*` from the environment. A value that is set and wrong is an error: the engine
    /// does not start with a Node configuration it cannot honor.
    pub fn from_env() -> Result<Self, String> {
        NodeConfig::from_env()
            .map(|cfg| Self::from_config(&cfg))
            .map_err(|err| err.to_string())
    }

    pub fn pool(&self) -> Option<&NodePool> {
        self.pool.as_ref()
    }

    /// What a caller of a Node action gets without a pool: the code and nothing about how the
    /// operator configures the engine. The hint goes to the log (once) and to the admin deploy error.
    pub fn call_error(&self) -> String {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| eprintln!("vitral: a Node action was called: {}", self.unavailable()));
        UNAVAILABLE_CODE.to_string()
    }

    /// The error of a Node module deployed without a pool, with what the operator can do about it.
    pub fn unavailable(&self) -> String {
        format!(
            "{UNAVAILABLE_CODE}: Node actions are off ({}); set VITRAL_NODE=spawn-unsafe for local \
             development, see docs/node-actions.md",
            self.reason
        )
    }

    pub fn module(&self) -> Option<Arc<Artifact>> {
        self.module
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn install(&self, module: Option<Arc<Artifact>>) {
        *self.module.write().unwrap_or_else(|e| e.into_inner()) = module;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_has_no_pool_and_says_why() {
        let rt = NodeRuntime::off();
        assert!(rt.pool().is_none());
        let message = rt.unavailable();
        assert!(
            message.starts_with("node_runtime_unavailable: "),
            "{message}"
        );
        assert!(message.contains("VITRAL_NODE is not set"), "{message}");
        assert!(rt.module().is_none());
        // A caller gets the code alone.
        assert_eq!(rt.call_error(), "node_runtime_unavailable");
    }

    #[test]
    fn sidecar_is_not_available_yet() {
        let cfg = NodeConfig {
            mode: Mode::Sidecar,
            workers: 1,
            egress: super::super::config::Egress::Guarded,
            node_bin: None,
        };
        let rt = NodeRuntime::from_config(&cfg);
        assert!(rt.pool().is_none());
        assert!(rt.unavailable().contains("sidecar"));
    }

    #[test]
    fn the_module_is_swapped() {
        let rt = NodeRuntime::off();
        rt.install(Some(Arc::new(Artifact {
            hash: "h".into(),
            source: "s".into(),
        })));
        assert_eq!(rt.module().unwrap().hash, "h");
        rt.install(None);
        assert!(rt.module().is_none());
    }
}
