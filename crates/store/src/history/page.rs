//! Port of `history-page.ts`: bounded pages of whole turn blocks, cut from a
//! compact replay, with opaque cursors.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use egoista_contracts::DomainEvent;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::replay::{carries_context_window, counts_tokens};
use super::{history_turn_key, HistoryEntry};

/// Newest whole turns sent when a client asks for a page without a size.
pub const DEFAULT_HISTORY_PAGE_TURNS: usize = 10;

/// What the rows before a cut still hold open: the latest usage and unanswered requests.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HistoryCarry {
    pub usage: Option<HistoryEntry>,
    /// The latest usage with a context window; `usage` itself when that has one.
    pub context_usage: Option<HistoryEntry>,
    pub approvals: HashMap<String, HistoryEntry>,
    pub user_inputs: HashMap<String, HistoryEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPageCursor {
    pub seq: i64,
    pub turn_hash: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HistoryPageInfo {
    #[serde(rename = "olderCursor")]
    pub older_cursor: Option<String>,
    #[serde(rename = "snapshotSeq")]
    pub snapshot_seq: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HistoryPage {
    pub events: Vec<HistoryEntry>,
    pub page: HistoryPageInfo,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
}

/// A cursor this server never issued for the requested thread.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid history cursor")]
pub struct InvalidHistoryCursorError;

#[derive(Clone, Debug)]
struct Block {
    start: usize,
    turns: usize,
    first_turn: Option<String>,
}

pub(crate) fn short_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut encoded = URL_SAFE_NO_PAD.encode(digest);
    encoded.truncate(16);
    encoded
}

/// Cursors name the turn that starts the oldest loaded block, hashed so a long
/// provider id cannot exceed the protocol's cursor length. The snapshot seq lets
/// a later read notice a rewrite that happened after the cursor was issued.
pub fn encode_history_cursor(thread_id: &str, cursor: &HistoryPageCursor) -> String {
    #[derive(Serialize)]
    struct Wire<'a> {
        v: u8,
        t: String,
        s: i64,
        k: &'a str,
    }
    let value = Wire { v: 1, t: short_hash(thread_id), s: cursor.seq, k: &cursor.turn_hash };
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(&value).expect("cursor serializes"))
}

pub fn decode_history_cursor(
    thread_id: &str,
    value: &str,
) -> Result<HistoryPageCursor, InvalidHistoryCursorError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(value.trim_end_matches('='))
        .map_err(|_| InvalidHistoryCursorError)?;
    let decoded: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| InvalidHistoryCursorError)?;
    let cursor = decoded.as_object().ok_or(InvalidHistoryCursorError)?;
    let seq = cursor.get("s").and_then(|s| s.as_f64()).ok_or(InvalidHistoryCursorError)?;
    let turn_hash = cursor.get("k").and_then(|k| k.as_str()).ok_or(InvalidHistoryCursorError)?;
    if cursor.get("v").and_then(|v| v.as_f64()) != Some(1.0)
        || cursor.get("t").and_then(|t| t.as_str()) != Some(short_hash(thread_id).as_str())
        || seq.fract() != 0.0
        || !(0.0..=9_007_199_254_740_991.0).contains(&seq)
        || turn_hash.is_empty()
    {
        return Err(InvalidHistoryCursorError);
    }
    Ok(HistoryPageCursor { seq: seq as i64, turn_hash: turn_hash.to_owned() })
}

/// A request for one page.
#[derive(Default)]
pub struct HistoryPageRequest<'a> {
    pub before: Option<HistoryPageCursor>,
    pub turn_limit: Option<usize>,
    #[allow(clippy::type_complexity)]
    pub is_stale: Option<&'a dyn Fn(&HistoryPageCursor, i64) -> bool>,
}

/// Cut one bounded page from a compact replay. Pages hold whole blocks: a block
/// ends only where every turn inside it has emitted its last event. The newest
/// page also carries the thread-level state that older blocks still own.
pub fn read_history_page(thread_id: &str, entries: &[HistoryEntry], request: HistoryPageRequest<'_>) -> HistoryPage {
    let snapshot_seq = entries.last().map_or(0, |entry| entry.seq);
    let turn_limit = request.turn_limit.unwrap_or(DEFAULT_HISTORY_PAGE_TURNS).max(1);
    let blocks = history_blocks(entries);
    let mut end = blocks.len();
    if let Some(cursor) = &request.before {
        let stale = request.is_stale.is_some_and(|is_stale| is_stale(cursor, snapshot_seq));
        let found = if stale {
            None
        } else {
            blocks.iter().position(|block| {
                block.first_turn.as_deref().is_some_and(|turn| short_hash(turn) == cursor.turn_hash)
            })
        };
        let Some(found) = found else {
            let mut page = read_history_page(
                thread_id,
                entries,
                HistoryPageRequest { turn_limit: Some(turn_limit), ..Default::default() },
            );
            page.reset = true;
            return page;
        };
        end = found;
    }
    if end == 0 {
        return HistoryPage {
            events: Vec::new(),
            page: HistoryPageInfo { older_cursor: None, snapshot_seq },
            reset: false,
        };
    }
    let mut first = end;
    let mut turns = 0;
    loop {
        first -= 1;
        turns += blocks[first].turns;
        if !(first > 0 && turns < turn_limit) {
            break;
        }
    }
    let start = blocks[first].start;
    let stop = if end < blocks.len() { blocks[end].start } else { entries.len() };
    let page = &entries[start..stop];
    let events = if request.before.is_some() {
        page.to_vec()
    } else {
        let mut events = carried_state(entries, start, &HistoryCarry::default());
        events.extend_from_slice(page);
        events
    };
    let older_cursor = (first > 0)
        .then(|| blocks[first].first_turn.as_deref())
        .flatten()
        .map(|turn| encode_history_cursor(thread_id, &HistoryPageCursor { seq: snapshot_seq, turn_hash: short_hash(turn) }));
    HistoryPage { events, page: HistoryPageInfo { older_cursor, snapshot_seq }, reset: false }
}

/// The newest page of a log whose older rows were never read. `tail` is the
/// compacted end of the log and shares no turn with the rows before it; `prior`
/// says what those rows leave open. `None` when the page would reach the tail's
/// first block, whose start may lie before the tail.
pub fn read_newest_history_page_from_tail(
    thread_id: &str,
    tail: &[HistoryEntry],
    turn_limit: usize,
    prior: impl FnOnce() -> HistoryCarry,
) -> Option<HistoryPage> {
    let blocks = history_blocks(tail);
    let mut first = blocks.len() as isize;
    let mut turns = 0;
    loop {
        first -= 1;
        turns += usize::try_from(first).ok().and_then(|index| blocks.get(index)).map_or(0, |block| block.turns);
        if !(first > 0 && turns < turn_limit) {
            break;
        }
    }
    if first <= 0 {
        return None;
    }
    let block = &blocks[first as usize];
    let snapshot_seq = tail.last()?.seq;
    let mut carry = prior();
    let tail_usage = tail.iter().any(|entry| matches!(&*entry.event, DomainEvent::UsageUpdated { .. }));
    let kept_before = |entry: &Option<HistoryEntry>| entry.as_ref().is_none_or(|entry| counts_tokens(&entry.event));
    // The rows before the tail may still hold a turn's counts the carry does not name: only
    // a report in the tail before the page tells which one the page carries.
    if tail_usage
        && !kept_before(&carry.usage)
        && !tail[..block.start].iter().any(|entry| matches!(&*entry.event, DomainEvent::UsageUpdated { .. }))
    {
        return None;
    }
    if tail_usage && !kept_before(&carry.usage) {
        carry.usage = None;
    }
    if tail.iter().any(|entry| carries_context_window(&entry.event)) {
        carry.context_usage = None;
    }
    let mut events = carried_state(tail, block.start, &carry);
    events.extend_from_slice(&tail[block.start..]);
    Some(HistoryPage {
        events,
        page: HistoryPageInfo {
            older_cursor: Some(encode_history_cursor(
                thread_id,
                &HistoryPageCursor { seq: snapshot_seq, turn_hash: short_hash(block.first_turn.as_deref()?) },
            )),
            snapshot_seq,
        },
        reset: false,
    })
}

fn history_blocks(entries: &[HistoryEntry]) -> Vec<Block> {
    let mut last_index: HashMap<&str, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(turn) = history_turn_key(&entry.event) {
            last_index.insert(turn, index);
        }
    }
    let mut blocks = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut block = Block { start: 0, turns: 0, first_turn: None };
    let mut reach: Option<usize> = None;
    for (index, entry) in entries.iter().enumerate() {
        let Some(turn) = history_turn_key(&entry.event) else { continue };
        // Every turn in the current block has finished: this turn starts the next.
        if block.turns > 0 && reach.is_none_or(|reach| index > reach) {
            blocks.push(std::mem::replace(&mut block, Block { start: index, turns: 0, first_turn: None }));
        }
        if seen.insert(turn) {
            block.turns += 1;
            if block.first_turn.is_none() {
                block.first_turn = Some(turn.to_owned());
            }
        }
        let last = last_index[turn];
        reach = Some(reach.map_or(last, |reach| reach.max(last)));
    }
    if !entries.is_empty() {
        blocks.push(block);
    }
    blocks
}

/// Replays the renderer's thread-level rules for the rows before a page. `prior`
/// is what rows before `entries` left open; those rows rank first, in log order.
fn carried_state(entries: &[HistoryEntry], end: usize, prior: &HistoryCarry) -> Vec<HistoryEntry> {
    let mut earlier: Vec<&HistoryEntry> = prior.approvals.values().chain(prior.user_inputs.values()).collect();
    if let Some(usage) = &prior.usage {
        earlier.push(usage);
    }
    if let Some(context) = &prior.context_usage
        && prior.usage.as_ref().map(|usage| usage.seq) != Some(context.seq) {
            earlier.push(context);
        }
    earlier.sort_by_key(|entry| entry.seq);
    let count = earlier.len() as i64;
    let ranks: HashMap<i64, i64> =
        earlier.iter().enumerate().map(|(index, entry)| (entry.seq, index as i64 - count)).collect();
    let rank = |entry: &HistoryEntry| ranks[&entry.seq];
    let mut usage = prior.usage.as_ref().map(rank);
    let mut context_usage = prior.context_usage.as_ref().map(rank);
    let mut approvals: HashMap<&str, i64> =
        prior.approvals.iter().map(|(id, entry)| (id.as_str(), rank(entry))).collect();
    let mut user_inputs: HashMap<&str, i64> =
        prior.user_inputs.iter().map(|(id, entry)| (id.as_str(), rank(entry))).collect();
    for (index, entry) in entries[..end].iter().enumerate() {
        let index = index as i64;
        match &*entry.event {
            event @ DomainEvent::UsageUpdated { .. } => {
                usage = Some(index);
                if carries_context_window(event) {
                    context_usage = Some(index);
                }
            }
            DomainEvent::ApprovalRequested { request } => {
                approvals.insert(&request.id, index);
            }
            DomainEvent::ApprovalResolved { id } => {
                approvals.remove(id.as_str());
            }
            DomainEvent::TurnCompleted { .. } => approvals.clear(),
            DomainEvent::UserInputRequested { request } => {
                user_inputs.insert(&request.id, index);
            }
            DomainEvent::UserInputResolved { id } => {
                user_inputs.remove(id.as_str());
            }
            DomainEvent::ThreadError { .. } => {
                // A failed thread can no longer answer anything it was asked.
                approvals.clear();
                user_inputs.clear();
            }
            _ => {}
        }
    }
    let mut carried: Vec<i64> = approvals.into_values().chain(user_inputs.into_values()).collect();
    carried.extend(usage);
    if context_usage != usage {
        carried.extend(context_usage);
    }
    carried.sort_unstable();
    carried
        .into_iter()
        .map(|index| {
            if index < 0 {
                earlier[(index + count) as usize].clone()
            } else {
                entries[index as usize].clone()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use egoista_contracts::{DomainEventStatus, ItemStatus};

    fn turn(id: &str) -> Vec<DomainEvent> {
        vec![
            turn_started(id, 1.0),
            item_completed(&message_item(&format!("{id}-m"), id, ItemStatus::Completed, "hi")),
            turn_completed(id, DomainEventStatus::Completed),
        ]
    }

    #[test]
    fn pages_whole_turns_newest_first_with_cursors() {
        let events: Vec<_> = (0..25).flat_map(|n| turn(&format!("t{n}"))).collect();
        let log = entries(events);
        let newest = read_history_page("thread", &log, HistoryPageRequest { turn_limit: Some(10), ..Default::default() });
        assert_eq!(newest.events.len(), 30);
        assert_eq!(newest.page.snapshot_seq, 75);
        let cursor = decode_history_cursor("thread", newest.page.older_cursor.as_ref().unwrap()).unwrap();
        let older = read_history_page(
            "thread",
            &log,
            HistoryPageRequest { before: Some(cursor), turn_limit: Some(10), ..Default::default() },
        );
        assert_eq!(older.events.first().unwrap().seq, 16);
        assert_eq!(older.events.last().unwrap().seq, 45);
        let cursor = decode_history_cursor("thread", older.page.older_cursor.as_ref().unwrap()).unwrap();
        let oldest = read_history_page("thread", &log, HistoryPageRequest { before: Some(cursor), ..Default::default() });
        assert_eq!(oldest.events.len(), 15);
        assert!(oldest.page.older_cursor.is_none());
    }

    #[test]
    fn rejects_a_cursor_of_another_thread_and_resets_a_stale_one() {
        let log = entries((0..3).flat_map(|n| turn(&format!("t{n}"))).collect());
        let page = read_history_page("a", &log, HistoryPageRequest { turn_limit: Some(1), ..Default::default() });
        let raw = page.page.older_cursor.unwrap();
        assert_eq!(decode_history_cursor("b", &raw), Err(InvalidHistoryCursorError));
        assert_eq!(decode_history_cursor("a", "not base64 json"), Err(InvalidHistoryCursorError));
        let cursor = decode_history_cursor("a", &raw).unwrap();
        let stale = |_: &HistoryPageCursor, _: i64| true;
        let reset = read_history_page(
            "a",
            &log,
            HistoryPageRequest { before: Some(cursor), turn_limit: Some(1), is_stale: Some(&stale) },
        );
        assert!(reset.reset);
        assert_eq!(reset.events.len(), 3);
    }

    #[test]
    fn keeps_interleaved_turns_in_one_block() {
        let log = entries(vec![
            turn_started("a", 1.0),
            turn_started("b", 2.0),
            turn_completed("a", DomainEventStatus::Completed),
            turn_completed("b", DomainEventStatus::Completed),
            turn_started("c", 3.0),
            turn_completed("c", DomainEventStatus::Completed),
        ]);
        let page = read_history_page("x", &log, HistoryPageRequest { turn_limit: Some(1), ..Default::default() });
        assert_eq!(page.events.len(), 2);
        let cursor = decode_history_cursor("x", page.page.older_cursor.as_ref().unwrap()).unwrap();
        let older = read_history_page("x", &log, HistoryPageRequest { before: Some(cursor), turn_limit: Some(1), ..Default::default() });
        assert_eq!(older.events.len(), 4);
    }

    #[test]
    fn carries_open_requests_and_the_latest_usage_into_the_newest_page() {
        let mut events = vec![usage(0.0, Some(100.0), true), approval_requested("ask")];
        events.extend(turn("t1"));
        events.push(user_input_requested("q", "t2"));
        events.extend(turn("t2"));
        let log = entries(events);
        let page = read_history_page("x", &log, HistoryPageRequest { turn_limit: Some(1), ..Default::default() });
        // The approval was cleared by t1's completion; usage and the question carry.
        let seqs: Vec<i64> = page.events.iter().map(|entry| entry.seq).collect();
        assert_eq!(seqs, vec![1, 6, 7, 8, 9]);
    }
}
