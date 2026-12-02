//! Concurrency cap for a client's action calls (`POST /api/action`).
//!
//! A client's action takes an isolate from the action group (or a Node worker) for as long as
//! it runs, up to 30 s, and the same group serves jobs and crons. Without a cap, a few slow
//! handlers called in a loop would leave scheduled work with `server busy`. Calls beyond the cap
//! are refused (`CallFail::Busy`, a 503) before anything runs. The caps sit below the group's size
//! so jobs and crons always have room: half of the isolates, half of the Node workers. The actions
//! a client's action calls (`ctx.runAction`) take slots from the same caps (`nested`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::isolate::CallFail;
use crate::registry::Tier;

/// Past this many tenants in the map, entries nobody holds a permit for are dropped.
const PRUNE_AT: usize = 1024;

pub struct ClientSlots {
    global: Arc<Semaphore>,
    node: Arc<Semaphore>,
    per_tenant: usize,
    tenants: Mutex<HashMap<String, Arc<Semaphore>>>,
}

/// Held while a client's action runs.
pub struct ClientPermit {
    _global: OwnedSemaphorePermit,
    _node: Option<OwnedSemaphorePermit>,
    _tenant: OwnedSemaphorePermit,
}

/// Held while an action that a client's action called (`ctx.runAction`) runs.
pub struct NestedPermit {
    _permit: OwnedSemaphorePermit,
}

impl ClientSlots {
    /// `isolates` is the size of the action group, `node_workers` the Node pool's (0 with Node
    /// off). The environment can set each cap (`VITRAL_ACTION_CLIENT_CONCURRENCY`,
    /// `VITRAL_ACTION_CLIENT_NODE_CONCURRENCY`, `VITRAL_ACTION_TENANT_CONCURRENCY`).
    pub fn sized(isolates: usize, node_workers: usize) -> Self {
        use crate::limits::env_usize;
        let global = env_usize("VITRAL_ACTION_CLIENT_CONCURRENCY", (isolates / 2).max(1)).max(1);
        let node = env_usize(
            "VITRAL_ACTION_CLIENT_NODE_CONCURRENCY",
            (node_workers / 2).max(1),
        )
        .max(1);
        let per_tenant =
            env_usize("VITRAL_ACTION_TENANT_CONCURRENCY", (global / 4).max(1)).max(1);
        Self::new(global, node, per_tenant)
    }

    pub fn new(global: usize, node: usize, per_tenant: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(global)),
            node: Arc::new(Semaphore::new(node)),
            per_tenant,
            tenants: Mutex::default(),
        }
    }

    /// A slot for one call of `tenant` on `tier`, or `Busy` if the engine, the tenant or (for a
    /// Node action) the Node workers have none free. Nothing waits: a client retries.
    pub fn enter(&self, tenant: &str, tier: Tier) -> Result<ClientPermit, CallFail> {
        let own = {
            let mut tenants = self
                .tenants
                .lock()
                .map_err(|_| CallFail::internal("slots lock poisoned"))?;
            if tenants.len() >= PRUNE_AT {
                tenants.retain(|_, sem| Arc::strong_count(sem) > 1);
            }
            tenants
                .entry(tenant.to_string())
                .or_insert_with(|| Arc::new(Semaphore::new(self.per_tenant)))
                .clone()
        };
        let busy = |_| CallFail::Busy;
        let _tenant = own.try_acquire_owned().map_err(busy)?;
        let _global = self.global.clone().try_acquire_owned().map_err(busy)?;
        let _node = match tier {
            Tier::Node => Some(self.node.clone().try_acquire_owned().map_err(busy)?),
            _ => None,
        };
        Ok(ClientPermit {
            _global,
            _node,
            _tenant,
        })
    }

    /// A slot for an action called from inside a client's call: the Node cap for a Node action, the
    /// global one for any other. The tree a client starts stays inside the caps that leave room for
    /// jobs, however many actions it fans out into. Like `enter`, it never waits: `Busy` at once.
    pub fn nested(&self, tier: Tier) -> Result<NestedPermit, CallFail> {
        let cap = match tier {
            Tier::Node => &self.node,
            _ => &self.global,
        };
        let _permit = cap
            .clone()
            .try_acquire_owned()
            .map_err(|_| CallFail::Busy)?;
        Ok(NestedPermit { _permit })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_busy(out: Result<ClientPermit, CallFail>) -> bool {
        matches!(out, Err(CallFail::Busy))
    }

    #[test]
    fn the_global_cap_refuses_and_frees_on_drop() {
        let slots = ClientSlots::new(2, 2, 2);
        let a = slots.enter("t1", Tier::Strict).ok().unwrap();
        let _b = slots.enter("t2", Tier::Strict).ok().unwrap();
        assert!(is_busy(slots.enter("t3", Tier::Strict)));
        drop(a);
        assert!(slots.enter("t3", Tier::Strict).is_ok());
    }

    #[test]
    fn one_tenant_cannot_take_every_slot() {
        let slots = ClientSlots::new(4, 4, 2);
        let _a = slots.enter("t1", Tier::Strict).ok().unwrap();
        let _b = slots.enter("t1", Tier::Strict).ok().unwrap();
        assert!(is_busy(slots.enter("t1", Tier::Strict)));
        // Another tenant still has room, and a refused call kept nothing.
        let _c = slots.enter("t2", Tier::Strict).ok().unwrap();
        let _d = slots.enter("t2", Tier::Strict).ok().unwrap();
        assert!(is_busy(slots.enter("t3", Tier::Strict)));
    }

    #[test]
    fn node_calls_have_their_own_cap_and_leave_strict_ones_alone() {
        let slots = ClientSlots::new(8, 1, 8);
        let _node = slots.enter("t1", Tier::Node).ok().unwrap();
        assert!(is_busy(slots.enter("t1", Tier::Node)));
        // The refused Node call gave its global slot back.
        let held: Vec<_> = (0..7)
            .map(|_| slots.enter("t1", Tier::Strict).ok().unwrap())
            .collect();
        assert!(is_busy(slots.enter("t1", Tier::Strict)));
        drop(held);
    }

    #[test]
    fn a_nested_call_counts_against_the_same_caps() {
        let slots = ClientSlots::new(3, 2, 3);
        // The client's own call holds one global and one Node slot.
        let top = slots.enter("t1", Tier::Node).ok().unwrap();
        let node = slots.nested(Tier::Node).ok().unwrap();
        assert!(matches!(slots.nested(Tier::Node), Err(CallFail::Busy)));
        // Strict actions use the global cap, which still has two free.
        let _a = slots.nested(Tier::Strict).ok().unwrap();
        let _b = slots.nested(Tier::Strict).ok().unwrap();
        assert!(matches!(slots.nested(Tier::Strict), Err(CallFail::Busy)));
        assert!(is_busy(slots.enter("t2", Tier::Strict)));
        drop(node);
        assert!(slots.nested(Tier::Node).is_ok());
        drop(top);
    }

    #[test]
    fn a_refused_call_holds_no_slot() {
        let slots = ClientSlots::new(1, 1, 1);
        let held = slots.enter("t1", Tier::Strict).ok().unwrap();
        assert!(is_busy(slots.enter("t1", Tier::Strict)));
        assert!(is_busy(slots.enter("t2", Tier::Strict)));
        drop(held);
        assert!(slots.enter("t2", Tier::Strict).is_ok());
    }
}
