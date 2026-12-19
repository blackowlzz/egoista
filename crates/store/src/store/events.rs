//! The event log: appends and the derived rows they feed, history reads, the
//! history index, restart recovery, inbox state, usage and provider transcripts.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use egoista_contracts::{
    ApprovalReview, ApprovalReviewStatus, DomainEvent, DomainEventStatus, Item, ItemRole, ItemStatus, ItemType,
    ProviderId, SubagentState,
};
use indexmap::{IndexMap, IndexSet};
use rusqlite::{OptionalExtension, params};

use super::{
    DerivedIndexRebuild, HISTORY_DELTA_RUNS_PER_THREAD, Store, now_ms, parse_domain_event,
    restart_interruption_message, to_provider_id,
};
use crate::error::Result;
use crate::history::page::HistoryCarry;
use crate::history::replay::carries_context_window;
use crate::history::tail::{HistoryTailRows, HistoryTailSource, RowsBefore, history_index_keys, is_history_state_event};
use crate::history::{HistoryEntry, event_type};
use crate::inbox_projection::{InboxProjection, affects_inbox_projection};
use crate::schema;
use crate::search::bounded_search_text;
use crate::store::types::{KeyedEvent, SerializedEventAppend, StoredUsageEvent};
use crate::subagent_runs;
use crate::usage::{UsageSample, UsageSummary, UsageTotal, add_usage, running_total, usage_increment, without_context};

/// What search finds of an event: messages and commands. Tool calls and errors stay out.
pub(crate) struct SearchableEntry {
    pub turn_id: String,
    pub created_at: f64,
    pub text: String,
}

pub(crate) fn searchable_entry(event: &DomainEvent) -> Option<SearchableEntry> {
    let DomainEvent::ItemCompleted { item } = event else { return None };
    let text = match item.type_ {
        ItemType::Message => item.text.clone()?,
        ItemType::Command => [item.command.as_deref(), item.text.as_deref()]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    if text.trim().is_empty() {
        return None;
    }
    let text = if item.type_ == ItemType::Message { text } else { bounded_search_text(&text) };
    Some(SearchableEntry { turn_id: item.turn_id.clone(), created_at: item.created_at, text })
}

fn user_submission_item_id(event: &DomainEvent) -> Option<&str> {
    match event {
        DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item }
            if item.type_ == ItemType::Message && item.role == Some(ItemRole::User) =>
        {
            Some(&item.id)
        }
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecoveryMutation {
    Start { event_type: &'static str, lifecycle_key: String, reopens: bool },
    Terminal { lifecycle_key: String },
    Error,
}

pub(crate) fn recovery_mutation(event: &DomainEvent) -> Option<RecoveryMutation> {
    let start = |key: String, reopens: bool| RecoveryMutation::Start { event_type: event_type(event), lifecycle_key: key, reopens };
    let terminal = |key: String| RecoveryMutation::Terminal { lifecycle_key: key };
    Some(match event {
        DomainEvent::TurnStarted { turn } => start(format!("turn:{}", turn.id), false),
        DomainEvent::TurnCompleted { turn_id, .. } => terminal(format!("turn:{turn_id}")),
        DomainEvent::ItemStarted { item } => start(format!("item:{}", item.id), false),
        // A background agent can outlive both its launcher and its parent turn.
        DomainEvent::ItemCompleted { item } => {
            if item.subagent.as_ref().is_some_and(|subagent| subagent.state == SubagentState::Running) {
                start(format!("item:{}", item.id), true)
            } else {
                terminal(format!("item:{}", item.id))
            }
        }
        // A request id asked again after its answer is a new question.
        DomainEvent::ApprovalRequested { request } => start(format!("approval:{}", request.id), true),
        DomainEvent::ApprovalResolved { id } => terminal(format!("approval:{id}")),
        DomainEvent::UserInputRequested { request } => start(format!("input:{}", *request.id), true),
        DomainEvent::UserInputResolved { id } => terminal(format!("input:{id}")),
        DomainEvent::ApprovalReviewStarted { review } => start(format!("review:{}", review.id), false),
        DomainEvent::ApprovalReviewCompleted { review } => terminal(format!("review:{}", review.id)),
        DomainEvent::ThreadError { .. } => RecoveryMutation::Error,
        _ => return None,
    })
}

/// What a dead (or force-stopped) runtime left open in one thread.
#[derive(Debug, Default)]
pub(crate) struct InterruptedThreadState {
    open_turns: IndexSet<String>,
    active_items: IndexMap<String, Item>,
    approvals: IndexSet<String>,
    user_inputs: IndexSet<String>,
    reviews: IndexMap<String, ApprovalReview>,
}

/// Options for [`Store::interrupted_lifecycle_events`].
#[derive(Clone, Copy, Debug)]
pub struct InterruptOptions {
    /// `false` leaves out sub-agents whose launching call already completed.
    pub launched_subagents: bool,
    /// Work the user stopped ends as interrupted rather than failed.
    pub stopped_by_user: bool,
}

impl Default for InterruptOptions {
    fn default() -> Self {
        Self { launched_subagents: true, stopped_by_user: false }
    }
}

/// The terminal events that settle every lifecycle a dead runtime left open.
fn interrupted_lifecycle_events(
    state: &InterruptedThreadState,
    at: i64,
    options: InterruptOptions,
    ended_at: Option<i64>,
) -> Vec<DomainEvent> {
    let mut events = Vec::new();
    for item in state.active_items.values() {
        // Only a sub-agent's row stays open after its launching call completed.
        if !options.launched_subagents && item.subagent.is_some() && item.status != ItemStatus::Started {
            continue;
        }
        let mut settled = item.clone();
        if item.status == ItemStatus::Started {
            // Omitting text preserves every persisted delta when the renderer folds this item.
            settled.text = None;
            if !options.stopped_by_user {
                settled.status = ItemStatus::Failed;
            }
        }
        if let Some(subagent) = settled.subagent.as_mut().filter(|subagent| subagent.state == SubagentState::Running) {
            subagent.state = SubagentState::Interrupted;
        }
        events.push(DomainEvent::ItemCompleted { item: settled });
    }
    for id in &state.approvals {
        events.push(DomainEvent::ApprovalResolved { id: id.clone() });
    }
    for id in &state.user_inputs {
        events.push(DomainEvent::UserInputResolved { id: id.clone() });
    }
    for review in state.reviews.values() {
        if review.status != ApprovalReviewStatus::InProgress {
            continue;
        }
        let mut review = review.clone();
        review.status = ApprovalReviewStatus::Aborted;
        review.completed_at = Some(at as f64);
        events.push(DomainEvent::ApprovalReviewCompleted { review });
    }
    for turn_id in &state.open_turns {
        events.push(DomainEvent::TurnCompleted {
            completed_at: ended_at.map(|at| at as f64),
            status: DomainEventStatus::Interrupted,
            turn_id: turn_id.clone(),
        });
    }
    events
}

const OPEN_RECOVERY_LIFECYCLES: &str = "SELECT recovery.thread_id, recovery.payload
   FROM recovery_lifecycles AS recovery
   INNER JOIN threads ON threads.id = recovery.thread_id
   LEFT JOIN recovery_errors AS errors ON errors.thread_id = recovery.thread_id
   WHERE (threads.closed_at IS NULL OR (
     recovery.event_type IN ('item.started', 'item.completed')
     AND json_extract(
       CASE WHEN json_valid(recovery.payload) THEN recovery.payload END,
       '$.item.subagent.state'
     ) = 'running'
   ))
     AND recovery.started_seq IS NOT NULL
     AND recovery.terminal_seq IS NULL
     AND recovery.payload IS NOT NULL
     AND (recovery.event_type <> 'turn.started' OR errors.event_seq IS NULL
          OR errors.event_seq < recovery.started_seq)";

const RECOVERY_EVENT_TYPES: &[&str] = &[
    "turn.started",
    "turn.completed",
    "thread.error",
    "item.started",
    "item.completed",
    "approval.requested",
    "approval.resolved",
    "user_input.requested",
    "user_input.resolved",
    "approval.review.started",
    "approval.review.completed",
];

const INBOX_EVENT_TYPES: &[&str] = &[
    "approval.requested",
    "approval.resolved",
    "user_input.requested",
    "user_input.resolved",
    "thread.error",
    "turn.completed",
];

fn sql_list(types: &[&str]) -> String {
    types.iter().map(|kind| format!("'{kind}'")).collect::<Vec<_>>().join(", ")
}

impl Store {
    // ---- appends -------------------------------------------------------------

    /// Returns the sequence number, which is what a client resumes from.
    pub fn append(&mut self, thread_id: &str, event: &DomainEvent) -> Result<i64> {
        let payload = crate::json::to_string(event)?;
        self.append_serialized(thread_id, event, now_ms(), &payload)
    }

    /// The exact stored JSON comes back so the push path can reuse its encoding.
    pub fn append_with_serialized_event(&mut self, thread_id: &str, event: &DomainEvent) -> Result<SerializedEventAppend> {
        let payload = crate::json::to_string(event)?;
        let seq = self.append_serialized(thread_id, event, now_ms(), &payload)?;
        Ok(SerializedEventAppend { seq, serialized_event: payload.into() })
    }

    /// Persist one window of records (several threads' coalesced deltas) in one
    /// transaction, keeping each exact event encoding for its push.
    pub fn append_batch_with_serialized_events(
        &mut self,
        records: &[(String, DomainEvent)],
    ) -> Result<Vec<SerializedEventAppend>> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let at = now_ms();
        self.tx(|store| {
            records
                .iter()
                .map(|(thread_id, event)| {
                    let payload = crate::json::to_string(event)?;
                    let seq = store.append_event_payload(thread_id, event, at, &payload)?;
                    Ok(SerializedEventAppend { seq, serialized_event: payload.into() })
                })
                .collect()
        })
    }

    fn append_serialized(&mut self, thread_id: &str, event: &DomainEvent, at: i64, payload: &str) -> Result<i64> {
        // Token deltas have no secondary index beyond the history keys their run
        // names once: one serialization and one prepared insert.
        if let DomainEvent::ItemDelta { turn_id, item_id, .. } = event {
            if self.continues_history_delta_run(thread_id, turn_id, item_id) {
                return self.insert_event_row(thread_id, at, payload);
            }
            let seq = self.tx(|store| {
                let seq = store.insert_event_row(thread_id, at, payload)?;
                store.index_history(seq, thread_id, event)?;
                Ok(seq)
            })?;
            self.remember_history_delta_run(thread_id, turn_id, item_id);
            return Ok(seq);
        }
        let derived = history_index_keys(event).next().is_some()
            || is_history_state_event(event)
            || (!self.ephemeral_threads.contains(thread_id) && searchable_entry(event).is_some())
            || matches!(event, DomainEvent::UsageUpdated { .. } | DomainEvent::DiffUpdated { .. })
            || affects_inbox_projection(event)
            || user_submission_item_id(event).is_some()
            || recovery_mutation(event).is_some();
        // A lone insert is already atomic; a transaction only when derived rows go with it.
        if !derived {
            return self.insert_event_row(thread_id, at, payload);
        }
        self.tx(|store| store.append_event_payload(thread_id, event, at, payload))
    }

    pub(crate) fn insert_event_row(&mut self, thread_id: &str, at: i64, payload: &str) -> Result<i64> {
        if let Some(cached) = self.replay_cache.get_mut(thread_id) {
            cached.tail = false;
        }
        self.conn
            .prepare_cached("INSERT INTO events (thread_id, at, payload) VALUES (?, ?, ?)")?
            .execute(params![thread_id, at, payload])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The event and every derived row; callers hold a transaction.
    pub(crate) fn append_event_payload(&mut self, thread_id: &str, event: &DomainEvent, at: i64, payload: &str) -> Result<i64> {
        let seq = self.insert_event_row(thread_id, at, payload)?;
        if let DomainEvent::ItemDelta { turn_id, item_id, .. } = event {
            // A rollback clears the remembered runs.
            if !self.continues_history_delta_run(thread_id, turn_id, item_id) {
                self.index_history(seq, thread_id, event)?;
                self.remember_history_delta_run(thread_id, turn_id, item_id);
            }
            return Ok(seq);
        }
        self.index_derived(seq, thread_id, at, event, payload, true)?;
        Ok(seq)
    }

    /// Every derived row of one non-delta event.
    fn index_derived(
        &mut self,
        seq: i64,
        thread_id: &str,
        at: i64,
        event: &DomainEvent,
        payload: &str,
        reported_now: bool,
    ) -> Result<()> {
        self.index_history(seq, thread_id, event)?;
        self.index_event(seq, thread_id, at, event)?;
        if matches!(event, DomainEvent::UsageUpdated { .. }) {
            self.index_usage_event(seq, thread_id, at, payload, reported_now, None)?;
        }
        if affects_inbox_projection(event) {
            self.index_inbox_event(seq, thread_id, event, payload)?;
        }
        if let Some(item_id) = user_submission_item_id(event) {
            self.index_user_submission(seq, thread_id, item_id)?;
        }
        if let DomainEvent::DiffUpdated { turn_id, .. } = event {
            self.index_turn_diff(seq, thread_id, turn_id)?;
        }
        if let Some(mutation) = recovery_mutation(event) {
            self.index_recovery_mutation(seq, thread_id, &mutation, payload)?;
        }
        Ok(())
    }

    fn continues_history_delta_run(&self, thread_id: &str, turn_id: &str, item_id: &str) -> bool {
        self.history_delta_runs
            .get(thread_id)
            .is_some_and(|runs| runs.iter().any(|(turn, item)| turn == turn_id && item == item_id))
    }

    fn remember_history_delta_run(&mut self, thread_id: &str, turn_id: &str, item_id: &str) {
        let runs = self.history_delta_runs.entry(thread_id.to_owned()).or_default();
        runs.insert((turn_id.to_owned(), item_id.to_owned()));
        if runs.len() > HISTORY_DELTA_RUNS_PER_THREAD {
            runs.shift_remove_index(0);
        }
    }

    pub(crate) fn index_history(&self, seq: i64, thread_id: &str, event: &DomainEvent) -> Result<()> {
        for key in history_index_keys(event) {
            self.conn
                .prepare_cached(
                    "INSERT INTO history_keys (thread_id, key, first_seq) VALUES (?, ?, ?)
                     ON CONFLICT (thread_id, key) DO UPDATE SET first_seq = excluded.first_seq
                     WHERE excluded.first_seq < history_keys.first_seq",
                )?
                .execute(params![thread_id, key, seq])?;
        }
        if is_history_state_event(event) {
            self.conn
                .prepare_cached("INSERT OR IGNORE INTO history_state_events (thread_id, type, seq) VALUES (?, ?, ?)")?
                .execute(params![thread_id, event_type(event), seq])?;
        }
        Ok(())
    }

    pub(crate) fn index_event(&mut self, seq: i64, thread_id: &str, at: i64, event: &DomainEvent) -> Result<()> {
        if self.ephemeral_threads.contains(thread_id) {
            return Ok(());
        }
        let Some(entry) = searchable_entry(event) else { return Ok(()) };
        self.index_search_entry(seq, thread_id, at, &entry)
    }

    /// `reported_now`: the event is being appended, so the chat's provider and account
    /// spent it. A rebuild keeps what the row it replaces recorded (`recorded`).
    fn index_usage_event(
        &mut self,
        seq: i64,
        thread_id: &str,
        at: i64,
        payload: &str,
        reported_now: bool,
        recorded: Option<&(String, Option<String>)>,
    ) -> Result<()> {
        let owner = if reported_now { self.thread(thread_id)? } else { None };
        let provider = owner.as_ref().map(|owner| owner.provider.to_string()).or_else(|| recorded.map(|r| r.0.clone()));
        let account = match &owner {
            Some(owner) => owner.account_id.clone(),
            None => recorded.and_then(|r| r.1.clone()),
        };
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO usage_events (event_seq, thread_id, at, payload, provider, account_id)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )?
            .execute(params![seq, thread_id, at, payload, provider, account])?;
        Ok(())
    }

    fn index_inbox_event(&self, seq: i64, thread_id: &str, event: &DomainEvent, payload: &str) -> Result<()> {
        let insert = || -> Result<()> {
            self.conn
                .prepare_cached("INSERT OR REPLACE INTO inbox_events (event_seq, thread_id, payload) VALUES (?, ?, ?)")?
                .execute(params![seq, thread_id, payload])?;
            Ok(())
        };
        let delete_request = |kind: &str, id: &str| -> Result<()> {
            self.conn
                .prepare_cached(
                    "DELETE FROM inbox_events
                     WHERE thread_id = ?
                       AND json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.type') = ?
                       AND json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.request.id') = ?",
                )?
                .execute(params![thread_id, kind, id])?;
            Ok(())
        };
        let delete_status = || -> Result<()> {
            self.conn
                .prepare_cached(
                    "DELETE FROM inbox_events
                     WHERE thread_id = ?
                       AND json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.type')
                         IN ('thread.error', 'turn.completed')",
                )?
                .execute([thread_id])?;
            Ok(())
        };
        match event {
            DomainEvent::ApprovalRequested { request } => {
                delete_request("approval.requested", &request.id)?;
                insert()
            }
            DomainEvent::UserInputRequested { request } => {
                delete_request("user_input.requested", &request.id)?;
                insert()
            }
            DomainEvent::ApprovalResolved { id } => delete_request("approval.requested", id),
            DomainEvent::UserInputResolved { id } => delete_request("user_input.requested", id),
            DomainEvent::ThreadError { .. } => {
                delete_status()?;
                insert()
            }
            DomainEvent::TurnCompleted { status, .. } => {
                delete_status()?;
                if *status == DomainEventStatus::Failed {
                    insert()?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn index_user_submission(&self, seq: i64, thread_id: &str, item_id: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO user_submission_items (thread_id, item_id, event_seq) VALUES (?, ?, ?)")?
            .execute(params![thread_id, item_id, seq])?;
        Ok(())
    }

    fn index_turn_diff(&self, seq: i64, thread_id: &str, turn_id: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO turn_diff_events (event_seq, thread_id, turn_id) VALUES (?, ?, ?)")?
            .execute(params![seq, thread_id, turn_id])?;
        Ok(())
    }

    fn index_recovery_mutation(&self, seq: i64, thread_id: &str, mutation: &RecoveryMutation, payload: &str) -> Result<()> {
        match mutation {
            RecoveryMutation::Start { event_type, lifecycle_key, reopens } => {
                self.conn
                    .prepare_cached(
                        "INSERT INTO recovery_lifecycles
                           (thread_id, lifecycle_key, event_type, started_seq, terminal_seq, payload)
                         VALUES (?, ?, ?, ?, NULL, ?)
                         ON CONFLICT (thread_id, lifecycle_key) DO UPDATE SET
                           event_type = excluded.event_type,
                           started_seq = excluded.started_seq,
                           terminal_seq = NULL,
                           payload = excluded.payload
                         WHERE recovery_lifecycles.terminal_seq IS NULL
                            OR (? AND recovery_lifecycles.terminal_seq < excluded.started_seq)",
                    )?
                    .execute(params![thread_id, lifecycle_key, event_type, seq, payload, *reopens as i64])?;
            }
            RecoveryMutation::Terminal { lifecycle_key } => {
                self.conn
                    .prepare_cached(
                        "INSERT INTO recovery_lifecycles
                           (thread_id, lifecycle_key, event_type, started_seq, terminal_seq, payload)
                         VALUES (?, ?, NULL, NULL, ?, NULL)
                         ON CONFLICT (thread_id, lifecycle_key) DO UPDATE SET
                           event_type = NULL,
                           started_seq = NULL,
                           terminal_seq = excluded.terminal_seq,
                           payload = NULL",
                    )?
                    .execute(params![thread_id, lifecycle_key, seq])?;
            }
            RecoveryMutation::Error => {
                self.conn
                    .prepare_cached(
                        "INSERT INTO recovery_errors (thread_id, event_seq) VALUES (?, ?)
                         ON CONFLICT (thread_id) DO UPDATE SET event_seq = excluded.event_seq",
                    )?
                    .execute(params![thread_id, seq])?;
            }
        }
        Ok(())
    }

    // ---- reads ---------------------------------------------------------------

    fn entries(&self, sql: &str, params: impl rusqlite::Params, context: &str) -> Result<Vec<HistoryEntry>> {
        let mut statement = self.conn.prepare_cached(sql)?;
        let mut rows = statement.query(params)?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let payload = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            if let Some(event) = parse_domain_event(payload, &context) {
                entries.push(HistoryEntry { seq, event: Arc::new(event) });
            }
        }
        Ok(entries)
    }

    /// The thread's history after `after_seq` (0 for all of it), skipping retired
    /// provider rows and rows this build cannot read.
    pub fn history(&self, thread_id: &str, after_seq: i64) -> Result<Vec<HistoryEntry>> {
        if self.deleting(thread_id) {
            return Ok(Vec::new());
        }
        self.entries(
            "SELECT e.seq, e.payload FROM events e
             LEFT JOIN provider_history_events p ON p.event_seq = e.seq
             WHERE e.thread_id = ? AND e.seq > ? AND (p.active IS NULL OR p.active = 1) ORDER BY e.seq",
            params![thread_id, after_seq],
            "history",
        )
    }

    /// Only locally recorded events, used to identify provider echoes of our own turns.
    pub fn local_history(&self, thread_id: &str) -> Result<Vec<HistoryEntry>> {
        if self.deleting(thread_id) {
            return Ok(Vec::new());
        }
        self.entries(
            "SELECT e.seq, e.payload FROM events e
             LEFT JOIN provider_history_events p ON p.event_seq = e.seq
             WHERE e.thread_id = ? AND p.event_seq IS NULL ORDER BY e.seq",
            [thread_id],
            "local history",
        )
    }

    pub fn last_seq(&self, thread_id: &str) -> Result<i64> {
        if self.deleting(thread_id) {
            return Ok(0);
        }
        let seq: Option<i64> =
            self.conn.prepare_cached("SELECT MAX(seq) FROM events WHERE thread_id = ?")?.query_row([thread_id], |row| row.get(0))?;
        Ok(seq.unwrap_or(0))
    }

    pub fn has_user_submission(&self, thread_id: &str, item_id: &str) -> Result<bool> {
        if self.deleting(thread_id) {
            return Ok(false);
        }
        self.exists("SELECT 1 FROM user_submission_items WHERE thread_id = ? AND item_id = ?", params![thread_id, item_id])
    }

    /// Latest retained item boundary, scoped to its owning thread. The history index
    /// bounds the rows read.
    pub fn item_snapshot(&self, thread_id: &str, item_id: &str) -> Result<Option<Item>> {
        if self.deleting(thread_id) {
            return Ok(None);
        }
        let key = format!("i:{item_id}");
        let first_seq = if self.history_indexed(thread_id) {
            match self.history_key_first_seqs(thread_id, std::slice::from_ref(&key)).get(&key) {
                Some(seq) => *seq,
                None => return Ok(None),
            }
        } else {
            0
        };
        let quoted = serde_json::to_string(item_id)?;
        let payload: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT e.payload FROM events e
                 LEFT JOIN provider_history_events p ON p.event_seq = e.seq
                 WHERE e.thread_id = ? AND e.seq >= ? AND COALESCE(p.active, 1) = 1
                   AND instr(e.payload, ?) > 0
                   AND json_extract(CASE WHEN json_valid(e.payload) THEN e.payload END, '$.item.id') = ?
                 ORDER BY e.seq DESC LIMIT 1",
            )?
            .query_row(params![thread_id, first_seq, quoted, item_id], |row| row.get(0))
            .optional()?;
        Ok(payload.and_then(|payload| match parse_domain_event(&payload, &"item snapshot")? {
            DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item } => Some(item),
            _ => None,
        }))
    }

    /// The final provider-owned patch shown for one turn.
    pub fn turn_diff(&self, thread_id: &str, turn_id: &str) -> Result<Option<String>> {
        if self.deleting(thread_id) {
            return Ok(None);
        }
        let payload: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT events.payload FROM turn_diff_events
                 INNER JOIN events ON events.seq = turn_diff_events.event_seq
                 WHERE turn_diff_events.thread_id = ? AND turn_diff_events.turn_id = ?
                 ORDER BY turn_diff_events.event_seq DESC LIMIT 1",
            )?
            .query_row(params![thread_id, turn_id], |row| row.get(0))
            .optional()?;
        Ok(payload.and_then(|payload| match parse_domain_event(&payload, &"turn diff")? {
            DomainEvent::DiffUpdated { diff, .. } => Some(diff),
            _ => None,
        }))
    }

    /// What a chat's agent said it wrote after `after_seq`: file changes and turn diffs.
    pub fn writes_after(&self, thread_id: &str, after_seq: i64) -> Result<Vec<DomainEvent>> {
        if self.deleting(thread_id) {
            return Ok(Vec::new());
        }
        Ok(self
            .entries(
                "SELECT e.seq, e.payload FROM events e
                 LEFT JOIN provider_history_events p ON p.event_seq = e.seq
                 WHERE e.thread_id = ? AND e.seq > ? AND (p.active IS NULL OR p.active = 1)
                   AND json_valid(e.payload)
                   AND (json_extract(e.payload, '$.type') = 'diff.updated'
                     OR (json_extract(e.payload, '$.type') IN ('item.started', 'item.completed')
                       AND json_extract(e.payload, '$.item.type') = 'file_change'))
                 ORDER BY e.seq",
                params![thread_id, after_seq],
                "file changes",
            )?
            .into_iter()
            .map(|entry| Arc::unwrap_or_clone(entry.event))
            .collect())
    }

    /// Build only non-default sidebar status rows in one database read.
    pub fn inbox_projections(&self) -> Result<HashMap<String, InboxProjection>> {
        let mut projections: HashMap<String, InboxProjection> = HashMap::new();
        let mut statement = self.conn.prepare_cached("SELECT thread_id, payload FROM inbox_events ORDER BY event_seq")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let thread_id: String = row.get(0)?;
            if self.deleting(&thread_id) {
                continue;
            }
            let Some(event) = parse_domain_event(row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?, &"inbox projections")
            else {
                continue;
            };
            let projection = projections.entry(thread_id.clone()).or_default();
            projection.apply(&event);
            if projection.is_empty() {
                projections.remove(&thread_id);
            }
        }
        Ok(projections)
    }

    /// Whether any turn of this chat ever completed, on any provider session.
    pub fn thread_has_completed_turn(&self, thread_id: &str) -> Result<bool> {
        if self.deleting(thread_id) {
            return Ok(false);
        }
        let mut before = i64::MAX;
        loop {
            let Some(entry) = self.last_history_state_event(thread_id, "turn.completed", before) else { return Ok(false) };
            if matches!(&*entry.event, DomainEvent::TurnCompleted { status: DomainEventStatus::Completed, .. }) {
                return Ok(true);
            }
            before = entry.seq;
        }
    }

    // ---- history index -------------------------------------------------------

    fn last_history_state_event(&self, thread_id: &str, kind: &str, mut before_seq: i64) -> Option<HistoryEntry> {
        loop {
            let row: (i64, String) = self
                .conn
                .prepare_cached(
                    "SELECT h.seq, e.payload FROM history_state_events h
                     JOIN events e ON e.seq = h.seq
                     LEFT JOIN provider_history_events p ON p.event_seq = h.seq
                     WHERE h.thread_id = ? AND h.type = ? AND h.seq < ?
                       AND (p.active IS NULL OR p.active = 1)
                     ORDER BY h.seq DESC LIMIT 1",
                )
                .ok()?
                .query_row(params![thread_id, kind, before_seq], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()
                .ok()??;
            if let Some(event) = parse_domain_event(&row.1, &"history") {
                return Some(HistoryEntry { seq: row.0, event: Arc::new(event) });
            }
            before_seq = row.0;
        }
    }

    fn open_history_requests(&self, thread_id: &str, kind: &str, after_seq: i64, before_seq: i64) -> HashMap<String, HistoryEntry> {
        let mut open = HashMap::new();
        let Ok(entries) = self.entries(
            "SELECT h.seq, e.payload FROM history_state_events h
             JOIN events e ON e.seq = h.seq
             LEFT JOIN provider_history_events p ON p.event_seq = h.seq
             WHERE h.thread_id = ? AND h.type IN (?, ?) AND h.seq > ? AND h.seq < ?
               AND (p.active IS NULL OR p.active = 1)
             ORDER BY h.seq",
            params![thread_id, format!("{kind}.requested"), format!("{kind}.resolved"), after_seq, before_seq],
            "history",
        ) else {
            return open;
        };
        for entry in entries {
            match &*entry.event {
                DomainEvent::ApprovalRequested { request } => {
                    open.insert(request.id.clone(), entry.clone());
                }
                DomainEvent::UserInputRequested { request } => {
                    open.insert(request.id.to_string(), entry.clone());
                }
                DomainEvent::ApprovalResolved { id } | DomainEvent::UserInputResolved { id } => {
                    open.remove(id);
                }
                _ => {}
            }
        }
        open
    }

    /// Index a thread that predates the index. `entries` must be the thread's whole
    /// history, read in the same step, so no row lands between.
    pub fn backfill_history_index(&mut self, thread_id: &str, entries: &[HistoryEntry]) -> Result<()> {
        if self.history_indexed(thread_id) || self.deleting(thread_id) {
            return Ok(());
        }
        self.tx(|store| {
            let mut first_seqs: IndexMap<String, i64> = IndexMap::new();
            for entry in entries {
                for key in history_index_keys(&entry.event) {
                    first_seqs.entry(key).or_insert(entry.seq);
                }
                if is_history_state_event(&entry.event) {
                    store
                        .conn
                        .prepare_cached("INSERT OR IGNORE INTO history_state_events (thread_id, type, seq) VALUES (?, ?, ?)")?
                        .execute(params![thread_id, event_type(&entry.event), entry.seq])?;
                }
            }
            for (key, seq) in first_seqs {
                store
                    .conn
                    .prepare_cached(
                        "INSERT INTO history_keys (thread_id, key, first_seq) VALUES (?, ?, ?)
                         ON CONFLICT (thread_id, key) DO UPDATE SET first_seq = excluded.first_seq
                         WHERE excluded.first_seq < history_keys.first_seq",
                    )?
                    .execute(params![thread_id, key, seq])?;
            }
            store.mark_history_indexed(thread_id)
        })
    }

    // ---- restart recovery ------------------------------------------------------

    fn interrupted_thread_states(
        &mut self,
        rows: Vec<(String, String)>,
    ) -> Result<IndexMap<String, InterruptedThreadState>> {
        let mut states: IndexMap<String, InterruptedThreadState> = IndexMap::new();
        for (thread_id, payload) in rows {
            // Leave newer-provider histories intact; they must not abort recovery of others.
            if self.thread(&thread_id)?.is_none() {
                continue;
            }
            let Some(event) = parse_domain_event(&payload, &"recovery for interrupted thread") else { continue };
            let state = states.entry(thread_id).or_default();
            match event {
                DomainEvent::TurnStarted { turn } => {
                    state.open_turns.insert(turn.id);
                }
                DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item } => {
                    state.active_items.insert(item.id.clone(), item);
                }
                DomainEvent::ApprovalRequested { request } => {
                    state.approvals.insert(request.id);
                }
                DomainEvent::UserInputRequested { request } => {
                    state.user_inputs.insert(request.id.to_string());
                }
                DomainEvent::ApprovalReviewStarted { review } => {
                    state.reviews.insert(review.id.clone(), review);
                }
                _ => {}
            }
        }
        Ok(states)
    }

    fn open_recovery_rows(&self, thread_id: Option<&str>) -> Result<Vec<(String, String)>> {
        let map = |row: &rusqlite::Row<'_>| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
        let rows = match thread_id {
            None => self
                .conn
                .prepare_cached(&format!("{OPEN_RECOVERY_LIFECYCLES} ORDER BY recovery.started_seq"))?
                .query_map([], map)?
                .collect::<Result<Vec<_>, _>>()?,
            Some(thread_id) => self
                .conn
                .prepare_cached(&format!("{OPEN_RECOVERY_LIFECYCLES} AND recovery.thread_id = ? ORDER BY recovery.started_seq"))?
                .query_map([thread_id], map)?
                .collect::<Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    /// Close event lifecycles that cannot still be live in this process: agent
    /// sessions and their approval callbacks died with the previous one. Returns
    /// the threads whose turn was cut.
    pub fn recover_interrupted_threads(&mut self) -> Result<Vec<String>> {
        let result = self.tx(|store| {
            let rows = store.open_recovery_rows(None)?;
            let at = now_ms();
            let mut recovered = Vec::new();
            for (thread_id, state) in store.interrupted_thread_states(rows)? {
                // An open turn ended when the old process last wrote to its chat.
                let ended_at = if state.open_turns.is_empty() {
                    None
                } else {
                    store
                        .conn
                        .prepare_cached("SELECT at FROM events WHERE thread_id = ? ORDER BY seq DESC LIMIT 1")?
                        .query_row([&thread_id], |row| row.get::<_, i64>(0))
                        .optional()?
                };
                for event in interrupted_lifecycle_events(&state, at, InterruptOptions::default(), ended_at) {
                    let payload = crate::json::to_string(&event)?;
                    store.append_event_payload(&thread_id, &event, at, &payload)?;
                }
                if state.open_turns.is_empty() {
                    continue;
                }
                let notice = DomainEvent::ThreadError { message: restart_interruption_message(), thread_id: thread_id.clone() };
                let payload = crate::json::to_string(&notice)?;
                store.append_event_payload(&thread_id, &notice, at, &payload)?;
                store.touch_thread(&thread_id, true, at)?;
                recovered.push(thread_id);
            }
            // Sub-agents died with that process too; their parents' rows say so.
            for run in subagent_runs::interrupt_unfinished(&store.conn, at)? {
                let event = DomainEvent::ItemCompleted { item: subagent_runs::subagent_run_item(&run) };
                let payload = crate::json::to_string(&event)?;
                store.append_event_payload(&run.parent_thread_id, &event, at, &payload)?;
            }
            Ok(recovered)
        });
        if result.is_err() {
            // The appends and touches above also wrote to caches; a rollback does not undo those.
            self.thread_cache.clear();
            self.invalidate_sidebar_threads();
            self.search_revision += 1;
        }
        result
    }

    /// The terminal events for every lifecycle one thread's runtime left open; the
    /// caller records them.
    pub fn interrupted_lifecycle_events(&mut self, thread_id: &str, options: InterruptOptions) -> Result<Vec<DomainEvent>> {
        let rows = self.open_recovery_rows(Some(thread_id))?;
        let states = self.interrupted_thread_states(rows)?;
        Ok(states
            .get(thread_id)
            .map(|state| interrupted_lifecycle_events(state, now_ms(), options, None))
            .unwrap_or_default())
    }

    // ---- derived index rebuilds ----------------------------------------------------

    pub(crate) fn rebuild_derived_indexes(&mut self, rebuild: DerivedIndexRebuild) -> Result<()> {
        let mut types: Vec<&str> = Vec::new();
        if rebuild.search {
            types.push("item.completed");
        }
        if rebuild.usage {
            types.push("usage.updated");
        }
        if rebuild.inbox {
            types.extend(INBOX_EVENT_TYPES);
        }
        if rebuild.user_submission {
            types.extend(["item.started", "item.completed"]);
        }
        if rebuild.turn_diff {
            types.push("diff.updated");
        }
        if rebuild.recovery {
            types.extend(RECOVERY_EVENT_TYPES);
        }
        types.sort_unstable();
        types.dedup();
        let deleted = if self.thread_deletes.available {
            "AND thread_id NOT IN (SELECT thread_id FROM thread_deletions)"
        } else {
            ""
        };
        let batch_sql = format!(
            "SELECT seq, thread_id, at, payload FROM events
             WHERE seq > ?
               AND json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.type') IN ({})
               AND seq NOT IN (SELECT event_seq FROM provider_history_events WHERE active = 0)
               {deleted}
             ORDER BY seq LIMIT 5000",
            sql_list(&types)
        );
        self.tx(|store| {
            // Deleting every full-text row first tokenizes all of them again; a new table starts empty.
            if rebuild.search {
                store.conn.execute_batch(&format!("DROP TABLE session_search; {}", schema::SESSION_SEARCH_TABLE))?;
            }
            // The events do not say who spent a usage report; keep what its row recorded.
            let mut usage_owners: HashMap<i64, (String, Option<String>)> = HashMap::new();
            if rebuild.usage {
                let mut statement =
                    store.conn.prepare("SELECT event_seq, provider, account_id FROM usage_events WHERE provider IS NOT NULL")?;
                let rows = statement
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, (row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?))))?
                    .collect::<Result<Vec<_>, _>>()?;
                usage_owners.extend(rows);
                store.conn.execute_batch("DELETE FROM usage_events")?;
            }
            if rebuild.inbox {
                store.conn.execute_batch("DELETE FROM inbox_events")?;
            }
            if rebuild.user_submission {
                store.conn.execute_batch("DELETE FROM user_submission_items")?;
            }
            if rebuild.turn_diff {
                store.conn.execute_batch("DELETE FROM turn_diff_events")?;
            }
            if rebuild.recovery {
                store.conn.execute_batch("DELETE FROM recovery_lifecycles; DELETE FROM recovery_errors")?;
            }
            let mut cursor = 0i64;
            loop {
                let rows: Vec<(i64, String, i64, String)> = store
                    .conn
                    .prepare_cached(&batch_sql)?
                    .query_map([cursor], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                    .collect::<Result<_, _>>()?;
                let Some(last) = rows.last() else { break };
                cursor = last.0;
                for (seq, thread_id, at, payload) in rows {
                    let Some(event) = parse_domain_event(&payload, &format_args!("derived index rebuild at event seq {seq}"))
                    else {
                        continue;
                    };
                    if rebuild.search {
                        store.index_event(seq, &thread_id, at, &event)?;
                    }
                    if rebuild.usage && matches!(event, DomainEvent::UsageUpdated { .. }) {
                        store.index_usage_event(seq, &thread_id, at, &payload, false, usage_owners.get(&seq))?;
                    }
                    if rebuild.inbox && affects_inbox_projection(&event) {
                        store.index_inbox_event(seq, &thread_id, &event, &payload)?;
                    }
                    if rebuild.user_submission
                        && let Some(item_id) = user_submission_item_id(&event) {
                            store.index_user_submission(seq, &thread_id, item_id)?;
                        }
                    if rebuild.turn_diff
                        && let DomainEvent::DiffUpdated { turn_id, .. } = &event {
                            store.index_turn_diff(seq, &thread_id, turn_id)?;
                        }
                    if rebuild.recovery
                        && let Some(mutation) = recovery_mutation(&event) {
                            store.index_recovery_mutation(seq, &thread_id, &mutation, &payload)?;
                        }
                }
            }
            let save = |name: &str| -> Result<()> {
                store.conn.execute("INSERT OR REPLACE INTO schema_migrations (name) VALUES (?)", [name])?;
                Ok(())
            };
            if rebuild.search {
                store.conn.execute_batch("INSERT INTO session_search (session_search) VALUES ('optimize')")?;
                save(schema::SEARCH_INDEX_VERSION)?;
            }
            if rebuild.usage {
                save(schema::USAGE_INDEX_VERSION)?;
            }
            if rebuild.inbox {
                save(schema::INBOX_INDEX_VERSION)?;
            }
            if rebuild.user_submission {
                save(schema::USER_SUBMISSION_INDEX_VERSION)?;
            }
            if rebuild.turn_diff {
                save(schema::TURN_DIFF_INDEX_VERSION)?;
            }
            if rebuild.recovery {
                save(schema::RECOVERY_STATE_VERSION)?;
            }
            Ok(())
        })
    }

    fn active_thread_rows(&self, thread_id: &str, types: &[&str]) -> Result<Vec<(i64, String)>> {
        let sql = format!(
            "SELECT seq, payload FROM events
             WHERE thread_id = ?
               AND seq NOT IN (SELECT event_seq FROM provider_history_events WHERE active = 0)
               AND json_extract(CASE WHEN json_valid(payload) THEN payload END, '$.type') IN ({})
             ORDER BY seq",
            sql_list(types)
        );
        let rows = self
            .conn
            .prepare_cached(&sql)?
            .query_map([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Terminal rows are compact tombstones: rebuild one thread so a removed
    /// terminal event exposes the retained start again.
    pub(crate) fn rebuild_thread_recovery_state(&self, thread_id: &str) -> Result<()> {
        self.conn.prepare_cached("DELETE FROM recovery_lifecycles WHERE thread_id = ?")?.execute([thread_id])?;
        self.conn.prepare_cached("DELETE FROM recovery_errors WHERE thread_id = ?")?.execute([thread_id])?;
        for (seq, payload) in self.active_thread_rows(thread_id, RECOVERY_EVENT_TYPES)? {
            let Some(event) = parse_domain_event(&payload, &"recovery index rebuild") else { continue };
            if let Some(mutation) = recovery_mutation(&event) {
                self.index_recovery_mutation(seq, thread_id, &mutation, &payload)?;
            }
        }
        Ok(())
    }

    /// The inbox index keeps only current state: rebuild one thread.
    pub(crate) fn rebuild_thread_inbox_state(&self, thread_id: &str) -> Result<()> {
        self.conn.prepare_cached("DELETE FROM inbox_events WHERE thread_id = ?")?.execute([thread_id])?;
        for (seq, payload) in self.active_thread_rows(thread_id, INBOX_EVENT_TYPES)? {
            let Some(event) = parse_domain_event(&payload, &"inbox index rebuild") else { continue };
            self.index_inbox_event(seq, thread_id, &event, &payload)?;
        }
        Ok(())
    }

    /// Re-index one restored row verbatim (`applyRestoreUndo`).
    pub(crate) fn index_restored_event(&mut self, seq: i64, thread_id: &str, at: i64, payload: &str) -> Result<()> {
        // The row is restored even when this build cannot read it; only derived indexing is skipped.
        let Some(event) = parse_domain_event(payload, &"restored transcript") else { return Ok(()) };
        self.index_derived(seq, thread_id, at, &event, payload, false)
    }

    // ---- provider transcripts ----------------------------------------------------

    /// Keep stable log positions so imported updates cannot invalidate local checkpoints.
    pub fn merge_provider_history(&mut self, thread_id: &str, revision: &str, entries: &[KeyedEvent]) -> Result<bool> {
        self.tx(|store| store.write_provider_history(thread_id, revision, entries))
    }

    pub(crate) fn write_provider_history(&mut self, thread_id: &str, revision: &str, entries: &[KeyedEvent]) -> Result<bool> {
        struct Link {
            seq: i64,
            payload: String,
            active: bool,
        }
        // A changed entry is retired by primary key from these rows. A key's newest
        // link is kept in `previous`; an older one still active is noted too.
        let mut previous: HashMap<String, Link> = HashMap::new();
        let mut older_active: HashMap<String, Vec<i64>> = HashMap::new();
        {
            let mut statement = self.conn.prepare_cached(
                "SELECT p.event_key, p.event_seq, p.active, e.payload FROM provider_history_events p
                 JOIN events e ON e.seq = p.event_seq WHERE p.thread_id = ? ORDER BY p.event_seq",
            )?;
            let rows = statement
                .query_map([thread_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, String>(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (key, seq, active, payload) in rows {
                if let Some(before) = previous.get(&key).filter(|before| before.active) {
                    older_active.entry(key.clone()).or_default().push(before.seq);
                }
                previous.insert(key, Link { seq, payload, active: active != 0 });
            }
        }
        let keys = serde_json::to_string(&entries.iter().map(|entry| entry.key.as_str()).collect::<Vec<_>>())?;
        let retired = self
            .conn
            .prepare_cached(
                "UPDATE provider_history_events SET active = 0
                 WHERE thread_id = ? AND active = 1 AND event_key NOT IN (SELECT value FROM json_each(?))",
            )?
            .execute(params![thread_id, keys])?;
        let mut changed = retired > 0;
        // After a restore the local log holds everything the provider saved until then.
        let restored_at: Option<i64> = self
            .conn
            .prepare_cached("SELECT restored_at FROM threads WHERE id = ?")?
            .query_row([thread_id], |row| row.get(0))
            .optional()?
            .flatten();
        let mut turn_at = self.thread(thread_id)?.map_or(0.0, |thread| thread.created_at as f64);
        for KeyedEvent { key, event } in entries {
            let payload = crate::json::to_string(event)?;
            if let DomainEvent::TurnStarted { turn } = event {
                turn_at = turn.created_at;
            }
            let existing = previous.get(key);
            let unchanged = existing.is_some_and(|existing| {
                existing.active
                    && (existing.payload == payload
                        || parse_domain_event(&existing.payload, &"provider history").as_ref() == Some(event))
            });
            let restored = restored_at.is_some_and(|restored| turn_at <= restored as f64);
            if !(retired > 0 && matches!(event, DomainEvent::ThreadStarted { .. })) && (unchanged || restored) {
                continue;
            }
            let retire = |seq: i64| -> Result<()> {
                self.conn
                    .prepare_cached("UPDATE provider_history_events SET active = 0 WHERE thread_id = ? AND event_seq = ?")?
                    .execute(params![thread_id, seq])?;
                Ok(())
            };
            if let Some(existing) = existing.filter(|existing| existing.active) {
                retire(existing.seq)?;
            }
            for seq in older_active.remove(key).unwrap_or_default() {
                retire(seq)?;
            }
            let at = match event {
                DomainEvent::ItemCompleted { item } | DomainEvent::ItemStarted { item } => item.created_at,
                DomainEvent::TurnStarted { turn } => turn.created_at,
                _ => turn_at,
            } as i64;
            let seq = self.append_event_payload(thread_id, event, at, &payload)?;
            self.conn
                .prepare_cached("INSERT INTO provider_history_events (thread_id, event_key, event_seq) VALUES (?, ?, ?)")?
                .execute(params![thread_id, key, seq])?;
            previous.insert(key.clone(), Link { seq, payload, active: true });
            changed = true;
        }
        self.conn
            .prepare_cached("UPDATE provider_history SET loaded_revision = ? WHERE thread_id = ?")?
            .execute(params![revision, thread_id])?;
        if changed {
            self.conn
                .prepare_cached(
                    "DELETE FROM session_search WHERE rowid IN
                     (SELECT event_seq FROM provider_history_events WHERE thread_id = ? AND active = 0)",
                )?
                .execute([thread_id])?;
            self.conn
                .prepare_cached(
                    "DELETE FROM usage_events WHERE event_seq IN
                     (SELECT event_seq FROM provider_history_events WHERE thread_id = ? AND active = 0)",
                )?
                .execute([thread_id])?;
            self.search_revision += 1;
            self.delete_saved_replay(thread_id)?;
            self.forget_replay(thread_id);
            self.rebuild_thread_inbox_state(thread_id)?;
            self.rebuild_thread_recovery_state(thread_id)?;
        }
        Ok(changed)
    }

    // ---- usage -----------------------------------------------------------------

    /// Indexed usage rows, with who spent each.
    pub fn usage_events(&self) -> Result<Vec<StoredUsageEvent>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT u.thread_id, u.at, u.payload,
                    COALESCE(u.provider, t.provider) AS provider,
                    CASE WHEN u.provider IS NULL THEN t.account_id ELSE u.account_id END AS account_id
             FROM usage_events u JOIN threads t ON t.id = u.thread_id
             ORDER BY u.thread_id, u.event_seq",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(thread_id, at, payload, provider, account_id)| {
                let provider = to_provider_id(&provider)?;
                let DomainEvent::UsageUpdated { usage } = parse_domain_event(&payload, &"usage history")? else { return None };
                Some(StoredUsageEvent { thread_id, provider, account_id, at, usage })
            })
            .collect())
    }

    /// The thread's own total, and the day's total (since `since`) across the
    /// providers `counted` accepts.
    pub fn usage_summary(&mut self, thread_id: &str, since: i64, counted: &dyn Fn(ProviderId) -> bool) -> Result<UsageSummary> {
        if self.thread(thread_id)?.is_none() {
            return Ok(UsageSummary::default());
        }
        let parse = |payload: &str| -> Option<UsageSample> {
            match parse_domain_event(payload, &"usage summary")? {
                DomainEvent::UsageUpdated { usage } => {
                    Some(UsageSample { total: without_context(&usage), cumulative: usage.cumulative == Some(true) })
                }
                _ => None,
            }
        };
        let mut session = UsageTotal::default();
        let mut previous: Option<UsageTotal> = None;
        for payload in self.strings("SELECT payload FROM usage_events WHERE thread_id = ? ORDER BY at, event_seq", [thread_id])? {
            let Some(sample) = parse(&payload) else { continue };
            let current = if sample.cumulative { running_total(sample.total, previous.as_ref()) } else { sample.total };
            let increment = if sample.cumulative { usage_increment(current, previous.as_ref()) } else { current };
            if sample.cumulative {
                previous = Some(current);
            }
            session = add_usage(session, increment);
        }

        // Seed each thread with its last running total before the window.
        let mut seeds: HashMap<String, UsageTotal> = HashMap::new();
        {
            let mut statement = self.conn.prepare_cached(
                "SELECT thread_id, payload FROM (
                   SELECT thread_id, payload,
                     ROW_NUMBER() OVER (PARTITION BY thread_id ORDER BY at DESC, event_seq DESC) AS position
                   FROM usage_events WHERE at < ? AND payload LIKE '%\"cumulative\":true%'
                 ) WHERE position = 1",
            )?;
            let rows = statement
                .query_map([since], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            for (thread, payload) in rows {
                if let Some(sample) = parse(&payload).filter(|sample| sample.cumulative) {
                    seeds.insert(thread, sample.total);
                }
            }
        }
        let mut today = UsageTotal::default();
        let mut statement = self.conn.prepare_cached(
            "SELECT u.thread_id, u.payload, COALESCE(u.provider, t.provider) AS provider
             FROM usage_events u JOIN threads t ON t.id = u.thread_id
             WHERE u.at >= ?
             ORDER BY u.thread_id, u.at, u.event_seq",
        )?;
        let rows = statement
            .query_map([since], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (thread, payload, provider) in rows {
            if provider.parse::<ProviderId>().is_ok_and(|provider| !counted(provider)) {
                continue;
            }
            let Some(sample) = parse(&payload) else { continue };
            let previous = seeds.get(&thread);
            let current = if sample.cumulative { running_total(sample.total, previous) } else { sample.total };
            let increment = if sample.cumulative { usage_increment(current, previous) } else { current };
            if sample.cumulative {
                seeds.insert(thread, current);
            }
            today = add_usage(today, increment);
        }
        Ok(UsageSummary { session, today })
    }
}

impl HistoryTailSource for Store {
    fn history_indexed(&self, thread_id: &str) -> bool {
        !self.deleting(thread_id)
            && self
                .exists(
                    "SELECT 1 FROM history_keys WHERE thread_id = ? AND key = ?",
                    params![thread_id, super::HISTORY_INDEX_COMPLETE_KEY],
                )
                .unwrap_or(false)
    }

    fn history_has_imported_turns(&self, thread_id: &str) -> bool {
        !self.deleting(thread_id)
            && self
                .exists(
                    "SELECT 1 FROM history_keys WHERE thread_id = ? AND key >= 't:import:' AND key < 't:import;' LIMIT 1",
                    [thread_id],
                )
                .unwrap_or(false)
    }

    fn history_rows_before(&self, thread_id: &str, before_seq: i64, range: RowsBefore) -> HistoryTailRows {
        let (limit, from_seq) = match range {
            RowsBefore::Limit(limit) => (limit, 0),
            RowsBefore::FromSeq(from) => (-1, from),
        };
        if self.deleting(thread_id) {
            return HistoryTailRows { entries: Vec::new(), oldest_seq: None, complete: limit >= 0 };
        }
        let rows: Vec<(i64, String)> = self
            .conn
            .prepare_cached(
                "SELECT e.seq, e.payload FROM events e
                 LEFT JOIN provider_history_events p ON p.event_seq = e.seq
                 WHERE e.thread_id = ? AND e.seq >= ? AND e.seq < ?
                   AND (p.active IS NULL OR p.active = 1)
                 ORDER BY e.seq DESC LIMIT ?",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![thread_id, from_seq, before_seq, limit], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .unwrap_or_default();
        let oldest_seq = rows.last().map(|row| row.0);
        let complete = limit >= 0 && (rows.len() as i64) < limit;
        let entries = rows
            .into_iter()
            .rev()
            .filter_map(|(seq, payload)| {
                Some(HistoryEntry { seq, event: Arc::new(parse_domain_event(&payload, &"history")?) })
            })
            .collect();
        HistoryTailRows { entries, oldest_seq, complete }
    }

    fn history_key_first_seqs(&self, thread_id: &str, keys: &[String]) -> HashMap<String, i64> {
        if keys.is_empty() || self.deleting(thread_id) {
            return HashMap::new();
        }
        let Ok(keys) = serde_json::to_string(keys) else { return HashMap::new() };
        self.conn
            .prepare_cached(
                "SELECT key, first_seq FROM history_keys
                 WHERE thread_id = ? AND key IN (SELECT value FROM json_each(?))",
            )
            .and_then(|mut statement| {
                statement.query_map(params![thread_id, keys], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
            })
            .unwrap_or_default()
    }

    /// What the rows before `seq` leave open, by the renderer's rules.
    fn history_carry_before(&self, thread_id: &str, seq: i64) -> HistoryCarry {
        if self.deleting(thread_id) {
            return HistoryCarry::default();
        }
        let usage = self.last_history_state_event(thread_id, "usage.updated", seq);
        let error = self.last_history_state_event(thread_id, "thread.error", seq);
        let completed = self.last_history_state_event(thread_id, "turn.completed", seq);
        let approvals = self.open_history_requests(
            thread_id,
            "approval",
            error.as_ref().map_or(0, |e| e.seq).max(completed.as_ref().map_or(0, |e| e.seq)),
            seq,
        );
        let user_inputs = self.open_history_requests(thread_id, "user_input", error.as_ref().map_or(0, |e| e.seq), seq);
        // Bounded: a chat whose agent never reports a window would otherwise be read to its start.
        let mut context_usage = None;
        let mut entry = usage.clone();
        for _ in 0..64 {
            let Some(current) = entry else { break };
            if carries_context_window(&current.event) {
                context_usage = Some(current);
                break;
            }
            entry = self.last_history_state_event(thread_id, "usage.updated", current.seq);
        }
        HistoryCarry { usage, context_usage, approvals, user_inputs }
    }
}

impl Store {
    /// Whether the index covers every row of the thread.
    pub fn history_indexed(&self, thread_id: &str) -> bool {
        HistoryTailSource::history_indexed(self, thread_id)
    }

    pub fn history_key_first_seqs(&self, thread_id: &str, keys: &[String]) -> HashMap<String, i64> {
        HistoryTailSource::history_key_first_seqs(self, thread_id, keys)
    }

    /// Distinct thread ids with a usage row, for callers that only need the set.
    pub fn usage_thread_ids(&self) -> Result<HashSet<String>> {
        Ok(self.strings("SELECT DISTINCT thread_id FROM usage_events", [])?.into_iter().collect())
    }
}
