//! Port of `history-tail.ts`: the newest history page read from the end of the
//! event log, without parsing the rows before it.

use std::collections::{BTreeSet, HashMap};

use egoista_contracts::DomainEvent;

use super::page::{read_newest_history_page_from_tail, HistoryCarry, HistoryPage, DEFAULT_HISTORY_PAGE_TURNS};
use super::replay::{compact_history_replay, needs_history_compaction};
use super::{event_type, history_item_id, history_turn_key, HistoryEntry};

/// The rows a newest page carries state from, besides the rows inside it.
pub const HISTORY_STATE_EVENT_TYPES: [&str; 7] = [
    "usage.updated",
    "approval.requested",
    "approval.resolved",
    "user_input.requested",
    "user_input.resolved",
    "turn.completed",
    "thread.error",
];

pub fn is_history_state_event(event: &DomainEvent) -> bool {
    HISTORY_STATE_EVENT_TYPES.contains(&event_type(event))
}

/// The turn and item an event names, as the history index stores them.
pub fn history_index_keys(event: &DomainEvent) -> impl Iterator<Item = String> + '_ {
    let turn = history_turn_key(event).map(|turn| format!("t:{turn}"));
    let item = history_item_id(event).map(|item| format!("i:{item}"));
    turn.into_iter().chain(item)
}

/// One read of the log's end: oldest row first, and whether no older row exists.
#[derive(Clone, Debug, Default)]
pub struct HistoryTailRows {
    pub entries: Vec<HistoryEntry>,
    /// The lowest sequence read, readable or not.
    pub oldest_seq: Option<i64>,
    pub complete: bool,
}

/// Which rows before a sequence one read takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowsBefore {
    /// The newest `limit` rows (`complete` when fewer exist).
    Limit(i64),
    /// Every row from this sequence on.
    FromSeq(i64),
}

/// The store's history index, as the bounded reader uses it.
pub trait HistoryTailSource {
    fn history_indexed(&self, thread_id: &str) -> bool;
    fn history_has_imported_turns(&self, thread_id: &str) -> bool;
    fn history_rows_before(&self, thread_id: &str, before_seq: i64, range: RowsBefore) -> HistoryTailRows;
    fn history_key_first_seqs(&self, thread_id: &str, keys: &[String]) -> HashMap<String, i64>;
    fn history_carry_before(&self, thread_id: &str, seq: i64) -> HistoryCarry;
}

const FIRST_READ_ROWS: i64 = 512;
const MAX_READ_ROWS: i64 = 8_192;

/// The newest page read from the end of the log. `None` when the index cannot
/// vouch for the result; the caller then compacts the whole log.
///
/// Reading newest first, the tail grows until no turn or item in it also occurs
/// in an older row (the index stores each key's first row). Compacting such a
/// tail alone gives the same events as compacting the whole log.
pub fn read_indexed_newest_history_page(
    source: &impl HistoryTailSource,
    thread_id: &str,
    turn_limit: Option<usize>,
    first_read_rows: Option<i64>,
) -> Option<HistoryPage> {
    // Imported provider turns display in time order, not log order.
    if !source.history_indexed(thread_id) || source.history_has_imported_turns(thread_id) {
        return None;
    }
    let limit = turn_limit.unwrap_or(DEFAULT_HISTORY_PAGE_TURNS).max(1);
    let mut tail: Vec<HistoryEntry> = Vec::new();
    let mut oldest_seq = i64::MAX;
    let mut first_named = i64::MAX;
    let mut rows = first_read_rows.unwrap_or(FIRST_READ_ROWS);
    loop {
        // A read that cut through a turn or item first reads back to the row
        // that names it; only a closed tail grows by whole chunks.
        let closing = first_named < oldest_seq;
        let read = source.history_rows_before(
            thread_id,
            oldest_seq,
            if closing { RowsBefore::FromSeq(first_named) } else { RowsBefore::Limit(rows) },
        );
        // The whole log fits in what was read: compacting it as before also
        // saves the replay that older pages are cut from.
        if read.complete {
            return None;
        }
        if closing {
            oldest_seq = first_named;
        } else {
            oldest_seq = read.oldest_seq?;
            rows = (rows * 2).min(MAX_READ_ROWS);
        }
        let mut keys = BTreeSet::new();
        for entry in &read.entries {
            keys.extend(history_index_keys(&entry.event));
            // Thread errors project as `thread-error:<n>` items; a real item with
            // such an id would depend on how many items came before the tail.
            if history_item_id(&entry.event).is_some_and(|id| id.starts_with("thread-error:")) {
                return None;
            }
        }
        let mut read_entries = read.entries;
        read_entries.append(&mut tail);
        tail = read_entries;
        let keys: Vec<String> = keys.into_iter().collect();
        let first_seqs = source.history_key_first_seqs(thread_id, &keys);
        for key in &keys {
            // A key the index never saw was written around it: trust nothing.
            first_named = first_named.min(*first_seqs.get(key)?);
        }
        if first_named < oldest_seq {
            continue;
        }
        // A tail that would not change cannot tell whether the rows before it would.
        if !needs_history_compaction(&tail) {
            continue;
        }
        let compacted = compact_history_replay(&tail);
        if let Some(page) = read_newest_history_page_from_tail(thread_id, &compacted, limit, || {
            source.history_carry_before(thread_id, oldest_seq)
        }) {
            return Some(page);
        }
    }
}
