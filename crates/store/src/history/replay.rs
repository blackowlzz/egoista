//! Port of `history-replay.ts`: removes superseded streaming and presentation
//! events from a fresh replay. The durable log stays untouched, and incremental
//! reads still return every event; only the state snapshot sent when opening a
//! thread is compacted.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use egoista_contracts::{DomainEvent, Item, ItemStatus};

use super::items::project_history_items;
use super::order::order_provider_history;
use super::{history_item_id, HistoryEntry};

fn is_replay_state_event(event: &DomainEvent) -> bool {
    matches!(
        event,
        DomainEvent::DiffUpdated { .. } | DomainEvent::PlanUpdated { .. } | DomainEvent::UsageUpdated { .. }
    )
}

/// A usage report with its own turn's token counts rather than running totals.
/// A later report never replaces it: clients add them up for what a chat used.
pub fn counts_tokens(event: &DomainEvent) -> bool {
    let DomainEvent::UsageUpdated { usage } = event else { return false };
    if usage.cumulative == Some(true) {
        return false;
    }
    usage.input_tokens != 0.0
        || usage.cached_input_tokens != 0.0
        || usage.output_tokens != 0.0
        || usage.reasoning_tokens != 0.0
        || usage.cost_usd.unwrap_or(0.0) != 0.0
}

/// A usage report that sets the context meter, not only the token counts.
pub fn carries_context_window(event: &DomainEvent) -> bool {
    matches!(event, DomainEvent::UsageUpdated { usage } if usage.context_window.is_some())
}

/// Whether compaction would change the replay at all.
pub fn needs_history_compaction(entries: &[HistoryEntry]) -> bool {
    let mut item_ids = HashSet::new();
    let (mut has_usage, mut has_diff, mut has_plan) = (false, false, false);
    for entry in entries {
        let event = &*entry.event;
        match event {
            DomainEvent::TurnStarted { .. } => {
                has_diff = false;
                has_plan = false;
            }
            DomainEvent::UsageUpdated { .. } => {
                if !counts_tokens(event) {
                    if has_usage {
                        return true;
                    }
                    has_usage = true;
                }
            }
            DomainEvent::DiffUpdated { .. } => {
                if has_diff {
                    return true;
                }
                has_diff = true;
            }
            DomainEvent::PlanUpdated { .. } => {
                if has_plan {
                    return true;
                }
                has_plan = true;
            }
            _ => {}
        }
        if let Some(id) = history_item_id(event)
            && !item_ids.insert(id) {
                return true;
            }
    }
    false
}

fn final_item_event(item: Item) -> DomainEvent {
    if item.status == ItemStatus::Started {
        DomainEvent::ItemStarted { item }
    } else {
        DomainEvent::ItemCompleted { item }
    }
}

/// The compact replay of a whole log (or of a tail that shares no turn or item
/// with the rows before it).
pub fn compact_history_replay(entries: &[HistoryEntry]) -> Vec<HistoryEntry> {
    if entries.is_empty() {
        return Vec::new();
    }
    let entries = order_provider_history(entries.to_vec());
    if !needs_history_compaction(&entries) {
        return entries;
    }

    let mut final_items: HashMap<String, Item> = project_history_items(&entries)
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect();
    // Item id -> (index of its first event, whether that event was a delta).
    let mut first_item_event: HashMap<&str, (usize, bool)> = HashMap::new();
    let mut last_usage = None;
    // A report without a context window leaves the meter on the last one that had it.
    let mut last_context_usage = None;
    let mut last_diffs: HashMap<&str, usize> = HashMap::new();
    let mut last_plan = None;
    for (index, entry) in entries.iter().enumerate() {
        let event = &*entry.event;
        match event {
            DomainEvent::TurnStarted { .. } => last_plan = None,
            DomainEvent::UsageUpdated { .. } => {
                last_usage = Some(index);
                if carries_context_window(event) {
                    last_context_usage = Some(index);
                }
            }
            DomainEvent::DiffUpdated { turn_id, .. } => {
                last_diffs.insert(turn_id, index);
            }
            DomainEvent::PlanUpdated { .. } => last_plan = Some(index),
            _ => {}
        }
        if let Some(id) = history_item_id(event) {
            first_item_event
                .entry(id)
                .or_insert((index, matches!(event, DomainEvent::ItemDelta { .. })));
        }
    }
    let mut retained: HashSet<usize> = last_diffs.values().copied().collect();
    retained.extend(last_usage);
    retained.extend(last_context_usage);
    retained.extend(last_plan);

    let mut compacted: Vec<HistoryEntry> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let event = &*entry.event;
        if is_replay_state_event(event) && !retained.contains(&index) && !counts_tokens(event) {
            continue;
        }
        let Some(item_id) = history_item_id(event) else {
            compacted.push(entry.clone());
            continue;
        };
        // A delta before an item boundary is legal recovery input, but its
        // synthesized timestamp is renderer-owned. Keep that rare sequence exact.
        let Some(&(first, first_is_delta)) = first_item_event.get(item_id) else {
            compacted.push(entry.clone());
            continue;
        };
        if first_is_delta {
            compacted.push(entry.clone());
            continue;
        }
        if index != first {
            continue;
        }
        match final_items.remove(item_id) {
            Some(item) => compacted.push(HistoryEntry { seq: entry.seq, event: Arc::new(final_item_event(item)) }),
            None => compacted.push(entry.clone()),
        }
    }

    // The compacted state covers every durable event in the source replay.
    let source_tail_seq = entries.last().map(|entry| entry.seq);
    if let (Some(last), Some(seq)) = (compacted.last_mut(), source_tail_seq) {
        last.seq = seq;
    }
    compacted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    #[test]
    fn folds_deltas_into_their_final_item_and_keeps_the_tail_seq() {
        let entries = entries(vec![
            turn_started("t1", 1.0),
            item_started(&message_item("m1", "t1", ItemStatus::Started, "")),
            item_delta("t1", "m1", "Hel"),
            item_delta("t1", "m1", "lo"),
            turn_completed("t1", egoista_contracts::DomainEventStatus::Completed),
        ]);
        let compacted = compact_history_replay(&entries);
        assert_eq!(compacted.len(), 3);
        let DomainEvent::ItemStarted { item } = &*compacted[1].event else { panic!() };
        assert_eq!(item.text.as_deref(), Some("Hello"));
        assert_eq!(compacted.last().unwrap().seq, 5);
    }

    #[test]
    fn keeps_each_turns_own_token_counts_and_the_latest_context_reading() {
        let entries = entries(vec![
            usage(10.0, Some(100.0), false),
            usage(0.0, None, true),
            usage(5.0, None, false),
            usage(0.0, None, true),
        ]);
        let compacted = compact_history_replay(&entries);
        // Both own-count reports, the context one (index 0 also counts tokens), the latest.
        assert_eq!(compacted.iter().map(|entry| entry.seq).collect::<Vec<_>>(), vec![1, 3, 4]);
    }

    #[test]
    fn leaves_a_log_that_needs_no_compaction_unchanged() {
        let entries = entries(vec![
            turn_started("t1", 1.0),
            item_completed(&message_item("m1", "t1", ItemStatus::Completed, "done")),
        ]);
        assert!(!needs_history_compaction(&entries));
        assert_eq!(compact_history_replay(&entries), entries);
    }

    #[test]
    fn orders_imported_turns_by_their_start_time() {
        let entries = entries(vec![
            thread_started("thread"),
            turn_started("local", 200.0),
            turn_started("import:old", 100.0),
        ]);
        let ordered = order_provider_history(entries);
        assert!(matches!(&*ordered[1].event, DomainEvent::TurnStarted { turn } if turn.id == "import:old"));
        assert_eq!(ordered.last().unwrap().seq, 3);
    }
}
