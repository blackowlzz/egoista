//! Durable queued prompts, diff review decisions and legacy design runs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use egoista_contracts::{DiffDecision, DomainEvent};
use rusqlite::{OptionalExtension, Row, params};

use super::{Store, StoreError, now_ms};
use crate::error::Result;
use crate::store::types::*;

fn to_queued_turn(row: &Row<'_>) -> rusqlite::Result<Option<StoredQueuedTurn>> {
    let thread_id: String = row.get("thread_id")?;
    let queue_id: String = row.get("queue_id")?;
    let payload: String = row.get("payload")?;
    let Ok(payload) = serde_json::from_str::<QueuedTurnPayload>(&payload) else {
        // A queued prompt only a newer build can read: a tombstone, never dispatched half-read.
        tracing::warn!("[store] skipped a queued turn this build cannot read (thread {thread_id}, queue {queue_id})");
        return Ok(None);
    };
    let intent: String = row.get("intent")?;
    let intent = match intent.as_str() {
        "steer" => QueuedTurnIntent::Steer,
        "normal" => QueuedTurnIntent::Normal,
        other => {
            tracing::warn!("[store] unknown queued turn intent '{other}', treating as normal");
            QueuedTurnIntent::Normal
        }
    };
    Ok(Some(StoredQueuedTurn {
        id: queue_id,
        thread_id,
        client_submission_id: row.get("client_submission_id")?,
        text: payload.text,
        attachments: payload.attachments,
        options: payload.options,
        created_at: row.get("created_at")?,
        intent,
        channel: payload.channel,
    }))
}

/// A new queued prompt (`Omit<StoredQueuedTurn, 'intent'>`).
#[derive(Clone, Debug)]
pub struct NewQueuedTurn {
    pub id: String,
    pub thread_id: String,
    pub client_submission_id: Option<String>,
    pub text: String,
    pub attachments: Vec<String>,
    pub options: TurnOptions,
    pub created_at: i64,
    pub channel: Option<QueueChannel>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueDirection {
    Up,
    Down,
}

impl Store {
    pub fn queued_turns(&self, thread_id: &str) -> Result<Vec<StoredQueuedTurn>> {
        let rows = self
            .conn
            .prepare_cached(
                "SELECT queued_turns.* FROM queued_turns
                 INNER JOIN threads ON threads.id = queued_turns.thread_id
                 WHERE queued_turns.thread_id = ? AND queued_turns.state = 'queued'
                   AND threads.closed_at IS NULL
                 ORDER BY queued_turns.position",
            )?
            .query_map([thread_id], to_queued_turn)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().flatten().collect())
    }

    /// Threads with queued prompts; shared until a queue changes.
    pub fn queued_thread_ids(&mut self) -> Result<Arc<HashSet<String>>> {
        if let Some(cached) = &self.queued_thread_ids_cache {
            return Ok(cached.clone());
        }
        let ids: HashSet<String> = self
            .strings(
                "SELECT DISTINCT queued_turns.thread_id FROM queued_turns
                 INNER JOIN threads ON threads.id = queued_turns.thread_id
                 WHERE queued_turns.state = 'queued' AND threads.closed_at IS NULL",
                [],
            )?
            .into_iter()
            .collect();
        let ids = Arc::new(ids);
        self.queued_thread_ids_cache = Some(ids.clone());
        Ok(ids)
    }

    pub fn has_queued_submission(&self, thread_id: &str, client_submission_id: &str) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM queued_turns WHERE thread_id = ? AND client_submission_id = ? LIMIT 1",
            params![thread_id, client_submission_id],
        )
    }

    pub fn enqueue_queued_turn(&mut self, turn: &NewQueuedTurn) -> Result<()> {
        let payload = serde_json::to_string(&QueuedTurnPayload {
            text: turn.text.clone(),
            attachments: turn.attachments.clone(),
            options: turn.options.clone(),
            channel: turn.channel,
        })?;
        self.tx(|store| {
            if !store.exists("SELECT 1 FROM threads WHERE id = ? AND closed_at IS NULL", [&turn.thread_id])? {
                return Err(StoreError::ThreadNotFound);
            }
            let position: i64 = store
                .conn
                .prepare_cached("SELECT COALESCE(MAX(position), -1) + 1 FROM queued_turns WHERE thread_id = ?")?
                .query_row([&turn.thread_id], |row| row.get(0))?;
            store
                .conn
                .prepare_cached(
                    "INSERT INTO queued_turns
                       (thread_id, queue_id, client_submission_id, position, state, intent, payload, created_at)
                     VALUES (?, ?, ?, ?, 'queued', 'normal', ?, ?)",
                )?
                .execute(params![turn.thread_id, turn.id, turn.client_submission_id, position, payload, turn.created_at])?;
            Ok(())
        })?;
        self.queued_thread_ids_cache = None;
        Ok(())
    }

    fn mutate_queued_turn(&mut self, thread_id: &str, queue_id: &str, state: &str, sql: &str) -> Result<bool> {
        let changed = self.tx(|store| {
            if !store.exists(
                "SELECT 1 FROM queued_turns WHERE thread_id = ? AND queue_id = ? AND state = ?",
                params![thread_id, queue_id, state],
            )? {
                return Ok(false);
            }
            store.conn.prepare_cached(sql)?.execute(params![thread_id, queue_id])?;
            Ok(true)
        })?;
        if changed {
            self.queued_thread_ids_cache = None;
        }
        Ok(changed)
    }

    pub fn delete_queued_turn(&mut self, thread_id: &str, queue_id: &str) -> Result<bool> {
        self.mutate_queued_turn(thread_id, queue_id, "queued", "DELETE FROM queued_turns WHERE thread_id = ? AND queue_id = ?")
    }

    pub fn move_queued_turn(&mut self, thread_id: &str, queue_id: &str, direction: QueueDirection) -> Result<bool> {
        self.tx(|store| {
            let Some(current): Option<i64> = store
                .conn
                .prepare_cached("SELECT position FROM queued_turns WHERE thread_id = ? AND queue_id = ? AND state = 'queued'")?
                .query_row(params![thread_id, queue_id], |row| row.get(0))
                .optional()?
            else {
                return Ok(false);
            };
            let sql = match direction {
                QueueDirection::Up => {
                    "SELECT queue_id, position FROM queued_turns
                     WHERE thread_id = ? AND state = 'queued' AND position < ?
                     ORDER BY position DESC LIMIT 1"
                }
                QueueDirection::Down => {
                    "SELECT queue_id, position FROM queued_turns
                     WHERE thread_id = ? AND state = 'queued' AND position > ?
                     ORDER BY position ASC LIMIT 1"
                }
            };
            let Some((adjacent_id, adjacent_position)): Option<(String, i64)> = store
                .conn
                .prepare_cached(sql)?
                .query_row(params![thread_id, current], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?
            else {
                return Ok(false);
            };
            store
                .conn
                .prepare_cached(
                    "UPDATE queued_turns SET position = CASE queue_id WHEN ? THEN ? WHEN ? THEN ? END
                     WHERE thread_id = ? AND queue_id IN (?, ?)",
                )?
                .execute(params![queue_id, adjacent_position, adjacent_id, current, thread_id, queue_id, adjacent_id])?;
            Ok(true)
        })
    }

    /// Claims a queued prompt for dispatch; a prompt this build cannot read stays queued.
    pub fn claim_queued_turn(
        &mut self,
        thread_id: &str,
        queue_id: &str,
        intent: QueuedTurnIntent,
    ) -> Result<Option<StoredQueuedTurn>> {
        let claimed = self.tx(|store| {
            let Some(stored) = store
                .conn
                .prepare_cached("SELECT * FROM queued_turns WHERE thread_id = ? AND queue_id = ? AND state = 'queued'")?
                .query_row(params![thread_id, queue_id], to_queued_turn)
                .optional()?
                .flatten()
            else {
                return Ok(None);
            };
            store
                .conn
                .prepare_cached("UPDATE queued_turns SET state = 'dispatching', intent = ? WHERE thread_id = ? AND queue_id = ?")?
                .execute(params![intent.as_str(), thread_id, queue_id])?;
            Ok(Some(StoredQueuedTurn { intent, ..stored }))
        })?;
        if claimed.is_some() {
            self.queued_thread_ids_cache = None;
        }
        Ok(claimed)
    }

    pub fn restore_queued_turn(&mut self, thread_id: &str, queue_id: &str) -> Result<bool> {
        self.mutate_queued_turn(
            thread_id,
            queue_id,
            "dispatching",
            "UPDATE queued_turns SET state = 'queued', intent = 'normal' WHERE thread_id = ? AND queue_id = ?",
        )
    }

    pub fn complete_queued_turn(&mut self, thread_id: &str, queue_id: &str) -> Result<bool> {
        self.mutate_queued_turn(thread_id, queue_id, "dispatching", "DELETE FROM queued_turns WHERE thread_id = ? AND queue_id = ?")
    }

    /// The prompt's event and the end of its claim commit together.
    pub fn append_and_complete_queued_turn(
        &mut self,
        thread_id: &str,
        queue_id: &str,
        event: &DomainEvent,
    ) -> Result<SerializedEventAppend> {
        let payload = crate::json::to_string(event)?;
        let seq = self.tx(|store| {
            if !store.exists(
                "SELECT 1 FROM queued_turns WHERE thread_id = ? AND queue_id = ? AND state = 'dispatching'",
                params![thread_id, queue_id],
            )? {
                return Err(StoreError::QueuedTurnNotClaimed);
            }
            let seq = store.append_event_payload(thread_id, event, now_ms(), &payload)?;
            store
                .conn
                .prepare_cached("DELETE FROM queued_turns WHERE thread_id = ? AND queue_id = ? AND state = 'dispatching'")?
                .execute(params![thread_id, queue_id])?;
            Ok(seq)
        })?;
        Ok(SerializedEventAppend { seq, serialized_event: payload.into() })
    }

    pub fn clear_queued_turns(&mut self, thread_id: &str) -> Result<()> {
        self.tx(|store| store.clear_queued_turns_inner(thread_id))
    }

    /// Returns the threads whose queues were cleared.
    pub fn clear_all_queued_turns(&mut self) -> Result<Vec<String>> {
        let ids = self.tx(|store| {
            let ids = store.strings("SELECT DISTINCT thread_id FROM queued_turns ORDER BY thread_id", [])?;
            for id in &ids {
                store.clear_queued_turns_inner(id)?;
            }
            Ok(ids)
        })?;
        if !ids.is_empty() {
            self.queued_thread_ids_cache = None;
        }
        Ok(ids)
    }

    pub(crate) fn clear_queued_turns_inner(&mut self, thread_id: &str) -> Result<()> {
        if !self.exists("SELECT 1 FROM queued_turns WHERE thread_id = ? LIMIT 1", [thread_id])? {
            return Ok(());
        }
        self.conn.prepare_cached("DELETE FROM queued_turns WHERE thread_id = ?")?.execute([thread_id])?;
        self.queued_thread_ids_cache = None;
        Ok(())
    }

    // ---- diff decisions ----------------------------------------------------

    pub fn set_diff_decision(&self, thread_id: &str, target_id: &str, decision: DiffDecision) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO diff_decisions (thread_id, target_id, decision) VALUES (?, ?, ?)
                 ON CONFLICT (thread_id, target_id) DO UPDATE SET decision = excluded.decision",
            )?
            .execute(params![thread_id, target_id, decision.to_string()])?;
        Ok(())
    }

    /// Forgets one decision, as when the reject it recorded was undone.
    pub fn clear_diff_decision(&self, thread_id: &str, target_id: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM diff_decisions WHERE thread_id = ? AND target_id = ?")?
            .execute(params![thread_id, target_id])?;
        Ok(())
    }

    fn parse_diff_decision(value: &str) -> Option<DiffDecision> {
        let parsed = value.parse().ok();
        if parsed.is_none() {
            tracing::warn!("[store] unknown diff decision '{value}', treating as undecided");
        }
        parsed
    }

    pub fn diff_decision(&self, thread_id: &str, target_id: &str) -> Result<Option<DiffDecision>> {
        if self.deleting(thread_id) {
            return Ok(None);
        }
        let value: Option<String> = self
            .conn
            .prepare_cached("SELECT decision FROM diff_decisions WHERE thread_id = ? AND target_id = ?")?
            .query_row(params![thread_id, target_id], |row| row.get(0))
            .optional()?;
        Ok(value.and_then(|value| Self::parse_diff_decision(&value)))
    }

    pub fn diff_decisions(&self, thread_id: &str, target_ids: &[String]) -> Result<HashMap<String, DiffDecision>> {
        let mut decisions = HashMap::new();
        if self.deleting(thread_id) || target_ids.is_empty() {
            return Ok(decisions);
        }
        let mut statement = self.conn.prepare_cached(
            "SELECT target_id, decision FROM diff_decisions
             WHERE thread_id = ? AND target_id IN (SELECT value FROM json_each(?))",
        )?;
        let rows = statement
            .query_map(params![thread_id, serde_json::to_string(target_ids)?], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (target, decision) in rows {
            if let Some(decision) = Self::parse_diff_decision(&decision) {
                decisions.insert(target, decision);
            }
        }
        Ok(decisions)
    }

    // ---- design runs (removed mode; kept rows only) ---------------------------

    pub fn set_design_run(&self, thread_id: &str, payload: &serde_json::Value) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO design_runs (thread_id, payload) VALUES (?, ?)
                 ON CONFLICT (thread_id) DO UPDATE SET payload = excluded.payload",
            )?
            .execute(params![thread_id, serde_json::to_string(payload)?])?;
        Ok(())
    }

    pub fn design_run(&self, thread_id: &str) -> Result<Option<serde_json::Value>> {
        let payload: Option<String> = self
            .conn
            .prepare_cached("SELECT payload FROM design_runs WHERE thread_id = ?")?
            .query_row([thread_id], |row| row.get(0))
            .optional()?;
        Ok(payload.map(|payload| serde_json::from_str(&payload)).transpose()?)
    }
}
