//! Port of `history-response.ts`: retain the response wrapper while a parsed
//! immutable replay remains current, so a cold open with several clients
//! serializes one replay once.

use std::sync::{Arc, Mutex, Weak};

use egoista_contracts::ApprovalMode;
use serde::Serialize;

use super::HistoryEntry;

/// The `thread.history` result.
#[derive(Debug, Serialize)]
pub struct HistoryResult {
    pub events: Arc<Vec<HistoryEntry>>,
    pub running: bool,
    pub approval: ApprovalMode,
}

type CacheEntry = (Weak<Vec<HistoryEntry>>, bool, ApprovalMode, Arc<HistoryResult>);

/// Keyed by the replay's identity (its allocation), like the TS `WeakMap`.
#[derive(Default)]
pub struct HistoryResponseProjector {
    cache: Mutex<Vec<CacheEntry>>,
}

impl HistoryResponseProjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn project(&self, events: &Arc<Vec<HistoryEntry>>, running: bool, approval: ApprovalMode) -> Arc<HistoryResult> {
        let mut cache = self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.retain(|(replay, ..)| replay.strong_count() > 0);
        if let Some((.., result)) = cache.iter().find(|(replay, cached_running, cached_approval, _)| {
            std::ptr::eq(replay.as_ptr(), Arc::as_ptr(events)) && *cached_running == running && *cached_approval == approval
        }) {
            return result.clone();
        }
        let result = Arc::new(HistoryResult { events: events.clone(), running, approval });
        cache.push((Arc::downgrade(events), running, approval, result.clone()));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    #[test]
    fn reuses_one_immutable_replay_per_running_state() {
        let project = HistoryResponseProjector::new();
        let events = Arc::new(entries(vec![turn_completed("turn-1", egoista_contracts::DomainEventStatus::Completed)]));
        let idle = project.project(&events, false, ApprovalMode::Ask);
        assert!(Arc::ptr_eq(&project.project(&events, false, ApprovalMode::Ask), &idle));
        assert!(!Arc::ptr_eq(&project.project(&events, false, ApprovalMode::Full), &idle));
        assert!(!Arc::ptr_eq(&project.project(&events, true, ApprovalMode::Ask), &idle));
        let copy = Arc::new(events.as_ref().clone());
        assert!(!Arc::ptr_eq(&project.project(&copy, false, ApprovalMode::Ask), &idle));
    }
}
