//! The invocation state of one worker channel.
//!
//! Workers are reused warm, so a callback from an earlier invocation (a promise nobody awaited, a
//! timer, an SDK retry) can arrive while a later one is live and would be authorized as that later
//! caller. Every frame from the worker carries the id of the invocation it belongs to, and only the
//! live id is accepted. Anything else is refused and counted, and the worker is not reused.

use std::fmt;

/// A worker is recycled after this many invocations, so a slow leak in customer code stays bounded.
pub const MAX_INVOCATIONS_PER_WORKER: u64 = 500;

#[derive(Debug, PartialEq, Eq)]
pub enum Accept {
    Ok,
    Refused,
}

#[derive(Debug)]
pub struct AlreadyLive;

impl fmt::Display for AlreadyLive {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an invocation is already live on this channel")
    }
}

impl std::error::Error for AlreadyLive {}

#[derive(Debug, Default)]
pub struct Invocations {
    live: Option<String>,
    refused: u64,
    served: u64,
    recycle: bool,
}

/// 128 random bits as 32 hex digits. Not a secret from the code it runs with; it only has to be
/// unguessable enough that a stale or confused frame cannot match by accident.
fn new_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

impl Invocations {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts an invocation and returns its id. One at a time.
    pub fn begin(&mut self) -> Result<String, AlreadyLive> {
        if self.live.is_some() {
            return Err(AlreadyLive);
        }
        let id = new_id();
        self.live = Some(id.clone());
        Ok(id)
    }

    /// Accepts a frame only if it carries the live id. Anything else is counted and marks the
    /// worker for recycling.
    pub fn accept(&mut self, frame_id: &str) -> Accept {
        if self.live.as_deref() == Some(frame_id) {
            return Accept::Ok;
        }
        self.refused += 1;
        self.recycle = true;
        Accept::Refused
    }

    /// Revokes the id: after this every frame with it is stale.
    pub fn end(&mut self) {
        if self.live.take().is_some() {
            self.served += 1;
            if self.served >= MAX_INVOCATIONS_PER_WORKER {
                self.recycle = true;
            }
        }
    }

    pub fn is_live(&self) -> bool {
        self.live.is_some()
    }

    /// Marks the worker as not reusable once the live invocation, if any, has ended.
    pub fn mark_recycle(&mut self) {
        self.recycle = true;
    }

    pub fn should_recycle(&self) -> bool {
        self.recycle
    }

    /// Frames refused so far for a stale or unknown invocation id.
    pub fn refused(&self) -> u64 {
        self.refused
    }

    pub fn served(&self) -> u64 {
        self.served
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_128_bit_and_distinct() {
        let mut inv = Invocations::new();
        let a = inv.begin().unwrap();
        inv.end();
        let b = inv.begin().unwrap();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn live_id_is_accepted_and_nothing_else() {
        let mut inv = Invocations::new();
        assert_eq!(
            inv.accept("anything"),
            Accept::Refused,
            "nothing is live yet"
        );
        let mut inv = Invocations::new();
        let id = inv.begin().unwrap();
        assert_eq!(inv.accept(&id), Accept::Ok);
        assert!(!inv.should_recycle());
        assert_eq!(inv.refused(), 0);
        assert_eq!(inv.accept("0000"), Accept::Refused);
        assert_eq!(inv.refused(), 1);
        assert!(inv.should_recycle());
        // The live id still works: a refusal does not end the invocation.
        assert_eq!(inv.accept(&id), Accept::Ok);
    }

    #[test]
    fn end_revokes_the_id() {
        let mut inv = Invocations::new();
        let id = inv.begin().unwrap();
        inv.end();
        assert!(!inv.is_live());
        assert_eq!(inv.accept(&id), Accept::Refused);
        assert!(inv.should_recycle());
        // A later invocation does not revive the old id.
        let next = inv.begin().unwrap();
        assert_eq!(inv.accept(&id), Accept::Refused);
        assert_eq!(inv.accept(&next), Accept::Ok);
        assert_eq!(inv.refused(), 2);
    }

    #[test]
    fn one_invocation_at_a_time() {
        let mut inv = Invocations::new();
        inv.begin().unwrap();
        assert!(inv.begin().is_err());
        inv.end();
        assert!(inv.begin().is_ok());
    }

    #[test]
    fn recycle_after_n_invocations() {
        let mut inv = Invocations::new();
        for _ in 0..MAX_INVOCATIONS_PER_WORKER - 1 {
            inv.begin().unwrap();
            inv.end();
        }
        assert!(!inv.should_recycle());
        inv.begin().unwrap();
        inv.end();
        assert!(inv.should_recycle());
        assert_eq!(inv.served(), MAX_INVOCATIONS_PER_WORKER);
    }

    #[test]
    fn mark_recycle_sticks() {
        let mut inv = Invocations::new();
        inv.begin().unwrap();
        inv.mark_recycle();
        inv.end();
        assert!(inv.should_recycle());
    }
}
