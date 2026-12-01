use std::collections::HashMap;

use serde_json::Value;

/// State the client keeps per subscription.
/// A `result` whose `commit` is less than or equal to the last applied one is dropped.
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    pub commit: i64,
    pub result: Value,
}

#[derive(Debug, Default)]
pub struct LiveState {
    by_id: HashMap<String, Applied>,
}

impl LiveState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `false` when the commit is discarded.
    pub fn apply(&mut self, id: &str, commit: i64, result: Value) -> bool {
        if let Some(prev) = self.by_id.get(id)
            && commit <= prev.commit {
                return false;
            }
        self.by_id.insert(
            id.to_string(),
            Applied {
                commit,
                result,
            },
        );
        true
    }

    pub fn get(&self, id: &str) -> Option<&Applied> {
        self.by_id.get(id)
    }
}
