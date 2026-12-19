//! Saved compact replays (`thread_replay_snapshots`) and their in-memory cache.
//!
//! Count and bytes are bounded separately: many short threads should not evict
//! one another, while the byte budget still bounds the parsed payloads. A replay
//! is written after the answer it was built for has gone out.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, params};

use super::{CachedReplay, Store};
use crate::error::Result;
use crate::history::HistoryEntry;

const REPLAY_SNAPSHOT_CACHE_LIMIT: usize = 64;
/// Disk snapshots duplicate a thread's compacted replay; recently written threads keep one.
pub(crate) const REPLAY_SNAPSHOT_DISK_LIMIT: i64 = REPLAY_SNAPSHOT_CACHE_LIMIT as i64;
const REPLAY_SNAPSHOT_CACHE_BYTE_LIMIT: usize = 16 * 1024 * 1024;
const REPLAY_SNAPSHOT_WRITE_DELAY: Duration = Duration::from_millis(250);
const UNSAVED_REPLAY_SNAPSHOT_LIMIT: usize = 16;
const UNSAVED_REPLAY_SNAPSHOT_BYTE_LIMIT: usize = 2 * REPLAY_SNAPSHOT_CACHE_BYTE_LIMIT;
/// A replay over the byte budget is kept alone, and only while it is being read.
const OVERSIZED_REPLAY_SNAPSHOT_BYTE_LIMIT: usize = UNSAVED_REPLAY_SNAPSHOT_BYTE_LIMIT;
const OVERSIZED_REPLAY_SNAPSHOT_IDLE: Duration = Duration::from_millis(60_000);

/// A replay read for a response, with the saved JSON when it came from disk.
#[derive(Clone, Debug)]
pub struct TailReplay {
    pub entries: Arc<Vec<HistoryEntry>>,
    /// The saved row as SQLite holds it, so the first response after a restart
    /// need not serialize the replay again.
    pub serialized_entries: Option<Arc<str>>,
}

impl Store {
    /// Whether the thread's current replay is already parsed in memory.
    pub fn has_tail_replay_snapshot_in_memory(&self, thread_id: &str) -> bool {
        self.replay_cache.get(thread_id).is_some_and(|cached| cached.tail)
    }

    /// The latest saved replay as an immutable base, even when a small tail is newer.
    pub fn replay_snapshot_base(&mut self, thread_id: &str) -> Result<Option<(i64, Arc<Vec<HistoryEntry>>)>> {
        if let Some(cached) = self.promote_cached_replay(thread_id) {
            return Ok(Some((cached.seq, cached.entries)));
        }
        self.write_unsaved_replay(thread_id);
        let row: Option<(i64, String)> = self
            .conn
            .prepare_cached("SELECT seq, payload FROM thread_replay_snapshots WHERE thread_id = ?")?
            .query_row([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((seq, payload)) = row else { return Ok(None) };
        let tail = seq == self.last_seq(thread_id)?;
        Ok(self.cache_replay_from_payload(thread_id, seq, &payload, tail)?.map(|entries| (seq, entries)))
    }

    /// The saved replay exactly as it stood at `seq`. Every rewrite of older
    /// history deletes the snapshot, so a replay still saved at that sequence
    /// describes the same older turns.
    pub fn replay_snapshot_at(&mut self, thread_id: &str, seq: i64) -> Result<Option<Arc<Vec<HistoryEntry>>>> {
        if let Some(cached) = self.replay_cache.get(thread_id) {
            if cached.seq != seq {
                return Ok(None);
            }
            return Ok(self.promote_cached_replay(thread_id).map(|cached| cached.entries));
        }
        self.write_unsaved_replay(thread_id);
        // A replay saved at another sequence is useless here; leave its payload unread.
        let row: Option<String> = self
            .conn
            .prepare_cached("SELECT payload FROM thread_replay_snapshots WHERE thread_id = ? AND seq = ?")?
            .query_row(params![thread_id, seq], |row| row.get(0))
            .optional()?;
        let Some(payload) = row else { return Ok(None) };
        let tail = seq == self.last_seq(thread_id)?;
        self.cache_replay_from_payload(thread_id, seq, &payload, tail)
    }

    /// The current replay for a response: from memory, or the saved row when it
    /// still covers the log's end.
    pub fn tail_replay_snapshot_for_response(&mut self, thread_id: &str) -> Result<Option<TailReplay>> {
        if let Some(cached) = self.replay_cache.get(thread_id) {
            // The saved row holds the same replay, so it is no tail either.
            if !cached.tail {
                return Ok(None);
            }
            return Ok(self
                .promote_cached_replay(thread_id)
                .map(|cached| TailReplay { entries: cached.entries, serialized_entries: None }));
        }
        self.write_unsaved_replay(thread_id);
        let row: Option<(i64, String)> = self
            .conn
            .prepare_cached(
                "SELECT snapshot.seq, snapshot.payload
                 FROM thread_replay_snapshots AS snapshot
                 WHERE snapshot.thread_id = ?
                   AND snapshot.seq = COALESCE(
                     (SELECT MAX(events.seq) FROM events WHERE events.thread_id = snapshot.thread_id),
                     0
                   )",
            )?
            .query_row([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((seq, payload)) = row else { return Ok(None) };
        let entries = self.cache_replay_from_payload(thread_id, seq, &payload, true)?;
        Ok(entries.map(|entries| TailReplay { entries, serialized_entries: Some(payload.into()) }))
    }

    /// Cache only renderer-ready derived data; the event log remains authoritative.
    /// `read_to_end` marks a replay built from every stored row: it stays the
    /// latest even when `seq` names an older event. Returns the saved JSON.
    pub fn save_replay_snapshot(
        &mut self,
        thread_id: &str,
        seq: i64,
        entries: Arc<Vec<HistoryEntry>>,
        read_to_end: bool,
    ) -> Result<Arc<str>> {
        let payload: Arc<str> = crate::json::to_string(entries.as_ref())?.into();
        self.take_unsaved_replay(thread_id);
        if self.unsaved_replays.len() < UNSAVED_REPLAY_SNAPSHOT_LIMIT
            && self.unsaved_replay_bytes + payload.len() <= UNSAVED_REPLAY_SNAPSHOT_BYTE_LIMIT
        {
            self.unsaved_replay_bytes += payload.len();
            self.unsaved_replays.insert(thread_id.to_owned(), (seq, payload.clone()));
            self.schedule_replay_write(Instant::now());
        } else {
            // Past the budget it is written now. Those waiting go first, so the rows
            // keep the order the replays were read in, which decides what pruning keeps.
            let waiting: Vec<String> = self.unsaved_replays.keys().cloned().collect();
            for waiting in waiting {
                self.write_unsaved_replay(&waiting);
            }
            self.write_replay_row(thread_id, seq, &payload)?;
        }
        let tail = read_to_end || seq == self.last_seq(thread_id)?;
        self.remember_replay(thread_id, seq, entries, payload.len(), tail);
        Ok(payload)
    }

    fn write_replay_row(&self, thread_id: &str, seq: i64, payload: &str) -> Result<()> {
        // REPLACE assigns a new rowid, so rowid order is write recency.
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO thread_replay_snapshots (thread_id, seq, payload) VALUES (?, ?, ?)")?
            .execute(params![thread_id, seq, payload])?;
        self.prune_replay_snapshots()
    }

    pub(crate) fn prune_replay_snapshots(&self) -> Result<()> {
        self.conn
            .prepare_cached(
                "DELETE FROM thread_replay_snapshots
                 WHERE rowid <= (
                   SELECT rowid FROM thread_replay_snapshots ORDER BY rowid DESC LIMIT 1 OFFSET ?
                 )",
            )?
            .execute([REPLAY_SNAPSHOT_DISK_LIMIT])?;
        Ok(())
    }

    pub(crate) fn delete_saved_replay(&self, thread_id: &str) -> Result<()> {
        self.conn.prepare_cached("DELETE FROM thread_replay_snapshots WHERE thread_id = ?")?.execute([thread_id])?;
        Ok(())
    }

    fn cache_replay_from_payload(
        &mut self,
        thread_id: &str,
        seq: i64,
        payload: &str,
        tail: bool,
    ) -> Result<Option<Arc<Vec<HistoryEntry>>>> {
        match serde_json::from_str::<Vec<HistoryEntry>>(payload) {
            Ok(entries) => {
                let entries = Arc::new(entries);
                self.remember_replay(thread_id, seq, entries.clone(), payload.len(), tail);
                Ok(Some(entries))
            }
            Err(_) => {
                self.delete_saved_replay(thread_id)?;
                self.delete_cached_replay(thread_id);
                Ok(None)
            }
        }
    }

    /// Most recently used last; an oversized replay's read time is refreshed.
    fn promote_cached_replay(&mut self, thread_id: &str) -> Option<CachedReplay> {
        let mut cached = self.replay_cache.shift_remove(thread_id)?;
        if cached.used_at.is_some() {
            cached.used_at = Some(Instant::now());
        }
        self.replay_cache.insert(thread_id.to_owned(), cached.clone());
        Some(cached)
    }

    fn remember_replay(&mut self, thread_id: &str, seq: i64, entries: Arc<Vec<HistoryEntry>>, bytes: usize, tail: bool) {
        self.delete_cached_replay(thread_id);
        if bytes > REPLAY_SNAPSHOT_CACHE_BYTE_LIMIT {
            if bytes > OVERSIZED_REPLAY_SNAPSHOT_BYTE_LIMIT {
                return;
            }
            // Alone: every other replay goes, and the next one kept evicts this one first.
            let others: Vec<String> = self.replay_cache.keys().cloned().collect();
            for other in others {
                self.delete_cached_replay(&other);
            }
            let now = Instant::now();
            self.replay_cache.insert(thread_id.to_owned(), CachedReplay { seq, entries, bytes, tail, used_at: Some(now) });
            self.replay_cache_bytes += bytes;
            if self.oversized_release_at.is_none() {
                self.oversized_release_at = Some(now + OVERSIZED_REPLAY_SNAPSHOT_IDLE);
            }
            return;
        }
        while self.replay_cache.len() >= REPLAY_SNAPSHOT_CACHE_LIMIT
            || self.replay_cache_bytes + bytes > REPLAY_SNAPSHOT_CACHE_BYTE_LIMIT
        {
            let Some(oldest) = self.replay_cache.keys().next().cloned() else { break };
            self.delete_cached_replay(&oldest);
        }
        self.replay_cache.insert(thread_id.to_owned(), CachedReplay { seq, entries, bytes, tail, used_at: None });
        self.replay_cache_bytes += bytes;
    }

    pub(crate) fn release_idle_oversized_replays(&mut self, now: Instant) {
        let mut kept = false;
        let idle: Vec<String> = self
            .replay_cache
            .iter()
            .filter_map(|(thread_id, cached)| {
                let used_at = cached.used_at?;
                if now.duration_since(used_at) >= OVERSIZED_REPLAY_SNAPSHOT_IDLE {
                    Some(thread_id.clone())
                } else {
                    kept = true;
                    None
                }
            })
            .collect();
        for thread_id in idle {
            self.delete_cached_replay(&thread_id);
        }
        if kept {
            self.oversized_release_at = Some(now + OVERSIZED_REPLAY_SNAPSHOT_IDLE);
        }
    }

    /// For a replay that no longer holds: neither kept in memory nor written later.
    pub(crate) fn forget_replay(&mut self, thread_id: &str) {
        self.take_unsaved_replay(thread_id);
        self.delete_cached_replay(thread_id);
    }

    fn take_unsaved_replay(&mut self, thread_id: &str) -> Option<(i64, Arc<str>)> {
        let unsaved = self.unsaved_replays.shift_remove(thread_id)?;
        self.unsaved_replay_bytes -= unsaved.1.len();
        Some(unsaved)
    }

    /// A replay only saves rebuilding it from the log; a failed write is dropped.
    pub(crate) fn write_unsaved_replay(&mut self, thread_id: &str) {
        let Some((seq, payload)) = self.take_unsaved_replay(thread_id) else { return };
        let _ = self.write_replay_row(thread_id, seq, &payload);
    }

    /// Writes the oldest waiting replay, one per delay, until none is left.
    pub(crate) fn schedule_replay_write(&mut self, now: Instant) {
        if self.replay_write_at.is_some() || self.unsaved_replays.is_empty() {
            return;
        }
        self.replay_write_at = Some(now + REPLAY_SNAPSHOT_WRITE_DELAY);
    }

    fn delete_cached_replay(&mut self, thread_id: &str) {
        if let Some(cached) = self.replay_cache.shift_remove(thread_id) {
            self.replay_cache_bytes -= cached.bytes;
        }
    }
}
