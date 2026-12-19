//! Checkpoint records, reversible restores, sub-agent runs and explicit history
//! maintenance (export, prune, fold, reclaim).

use std::io::Write as _;
use std::path::Path;

use rusqlite::types::ValueRef;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use super::{Store, StoreError, int_column, now_ms};
use crate::error::Result;
use crate::store::types::*;
use crate::subagent_runs::{self, StoredSubagentRun, SubagentRunChange};

/// One event row as a restore saves it (`SELECT e.*, p.event_key, p.active`).
#[derive(Debug, Serialize, Deserialize)]
struct SavedEventRow {
    seq: i64,
    thread_id: String,
    at: i64,
    payload: String,
    #[serde(default)]
    event_key: Option<String>,
    #[serde(default)]
    active: Option<i64>,
}

/// One checkpoint row as a restore saves it (`SELECT * FROM checkpoints`).
#[derive(Debug, Serialize, Deserialize)]
struct SavedCheckpointRow {
    id: i64,
    thread_id: String,
    seq: i64,
    commit_sha: String,
    label: String,
    created_at: i64,
}

fn to_checkpoint(row: &Row<'_>) -> rusqlite::Result<StoredCheckpoint> {
    Ok(StoredCheckpoint {
        id: row.get("id")?,
        thread_id: row.get("thread_id")?,
        seq: row.get("seq")?,
        commit: row.get("commit_sha")?,
        label: row.get("label")?,
        created_at: int_column(row, "created_at")?.unwrap_or(0),
    })
}

/// Every column of a row, as the TS archive wrote it.
fn row_to_json(row: &Row<'_>) -> rusqlite::Result<serde_json::Map<String, serde_json::Value>> {
    let mut object = serde_json::Map::new();
    for (index, name) in row.as_ref().column_names().iter().enumerate() {
        let value = match row.get_ref(index)? {
            ValueRef::Null => serde_json::Value::Null,
            ValueRef::Integer(value) => value.into(),
            ValueRef::Real(value) => value.into(),
            ValueRef::Text(text) => String::from_utf8_lossy(text).into_owned().into(),
            ValueRef::Blob(blob) => blob.iter().map(|byte| serde_json::Value::from(*byte)).collect(),
        };
        object.insert((*name).to_owned(), value);
    }
    Ok(object)
}

const ARCHIVED_TABLES: [&str; 9] = [
    "threads",
    "events",
    "provider_history",
    "provider_history_events",
    "thread_runtime_state",
    "checkpoints",
    "restore_undos",
    "diff_decisions",
    "design_runs",
];

impl Store {
    // ---- checkpoints -----------------------------------------------------------

    pub fn record_checkpoint_repository(&self, repo_path: &str) -> Result<()> {
        self.conn.prepare_cached("INSERT OR IGNORE INTO checkpoint_repositories(path) VALUES (?)")?.execute([repo_path])?;
        Ok(())
    }

    pub fn checkpoint_repositories(&self) -> Result<Vec<String>> {
        self.strings("SELECT path FROM checkpoint_repositories", [])
    }

    /// Every commit a checkpoint or a restore's undo still needs, per thread.
    pub fn checkpoint_references(&self) -> Result<Vec<CheckpointReference>> {
        let mut result: indexmap::IndexMap<String, CheckpointReference> = indexmap::IndexMap::new();
        let mut add = |store: &Store, thread_id: String, commit: String| -> Result<()> {
            if !result.contains_key(&thread_id) {
                let Some((project_path, worktree_path)) = store
                    .conn
                    .prepare_cached("SELECT project_path, worktree_path FROM threads WHERE id = ?")?
                    .query_row([&thread_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))
                    .optional()?
                else {
                    return Ok(());
                };
                result.insert(
                    thread_id.clone(),
                    CheckpointReference {
                        thread_id: thread_id.clone(),
                        project_path,
                        worktree_path: worktree_path.filter(|path| !path.is_empty()),
                        commits: Vec::new(),
                    },
                );
            }
            let entry = result.get_mut(&thread_id).expect("inserted above");
            if !entry.commits.contains(&commit) {
                entry.commits.push(commit);
            }
            Ok(())
        };
        let checkpoints: Vec<(String, String)> = self
            .conn
            .prepare_cached("SELECT thread_id, commit_sha FROM checkpoints ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (thread_id, commit) in checkpoints {
            add(self, thread_id, commit)?;
        }
        let undos: Vec<(String, String, String)> = self
            .conn
            .prepare_cached("SELECT thread_id, snapshot_commit, checkpoints_json FROM restore_undos ORDER BY rowid")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<_, _>>()?;
        for (thread_id, snapshot, saved) in undos {
            add(self, thread_id.clone(), snapshot)?;
            for checkpoint in serde_json::from_str::<Vec<SavedCheckpointRow>>(&saved)? {
                add(self, thread_id.clone(), checkpoint.commit_sha)?;
            }
        }
        Ok(result.into_values().collect())
    }

    pub fn add_checkpoint(&self, thread_id: &str, seq: i64, commit: &str, label: &str) -> Result<StoredCheckpoint> {
        let created_at = now_ms();
        self.conn
            .prepare_cached("INSERT INTO checkpoints (thread_id, seq, commit_sha, label, created_at) VALUES (?, ?, ?, ?, ?)")?
            .execute(params![thread_id, seq, commit, label, created_at])?;
        Ok(StoredCheckpoint {
            id: self.conn.last_insert_rowid(),
            thread_id: thread_id.to_owned(),
            seq,
            commit: commit.to_owned(),
            label: label.to_owned(),
            created_at,
        })
    }

    pub fn checkpoints(&self, thread_id: &str) -> Result<Vec<StoredCheckpoint>> {
        if self.deleting(thread_id) {
            return Ok(Vec::new());
        }
        let rows = self
            .conn
            .prepare_cached("SELECT * FROM checkpoints WHERE thread_id = ? ORDER BY seq")?
            .query_map([thread_id], to_checkpoint)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn checkpoint(&self, id: i64) -> Result<Option<StoredCheckpoint>> {
        let checkpoint = self
            .conn
            .prepare_cached("SELECT * FROM checkpoints WHERE id = ?")?
            .query_row([id], to_checkpoint)
            .optional()?;
        Ok(checkpoint.filter(|checkpoint| !self.deleting(&checkpoint.thread_id)))
    }

    /// Drop everything after a point in the conversation, so the transcript and
    /// the repository tell the same story.
    fn truncate_after(&mut self, thread_id: &str, seq: i64) -> Result<()> {
        self.delete_saved_replay(thread_id)?;
        self.forget_replay(thread_id);
        // Sequence numbers are never reused: a client that saw a removed event
        // holds a cursor in (seq, through]. Widen the range across restores.
        self.conn
            .prepare_cached(
                "UPDATE threads SET
                   history_rewrite_after = MIN(COALESCE(history_rewrite_after, ?), ?),
                   history_rewrite_through = MAX(COALESCE(history_rewrite_through, 0), removed.through)
                 FROM (SELECT MAX(seq) AS through FROM events WHERE thread_id = ? AND seq > ?) AS removed
                 WHERE id = ? AND removed.through IS NOT NULL",
            )?
            .execute(params![seq, seq, thread_id, seq, thread_id])?;
        self.conn
            .prepare_cached("DELETE FROM session_search WHERE rowid IN (SELECT seq FROM events WHERE thread_id = ? AND seq > ?)")?
            .execute(params![thread_id, seq])?;
        self.search_revision += 1;
        for sql in [
            "DELETE FROM events WHERE thread_id = ? AND seq > ?",
            "DELETE FROM checkpoints WHERE thread_id = ? AND seq > ?",
            // Keys whose first row was removed name no remaining row; the complete mark stays.
            "DELETE FROM history_keys WHERE thread_id = ? AND first_seq > ?",
            "DELETE FROM history_state_events WHERE thread_id = ? AND seq > ?",
        ] {
            self.conn.prepare_cached(sql)?.execute(params![thread_id, seq])?;
        }
        self.history_delta_runs.remove(thread_id);
        self.rebuild_thread_inbox_state(thread_id)?;
        self.rebuild_thread_recovery_state(thread_id)
    }

    /// Save and remove the conversation tail so a restore remains reversible.
    /// `files`: the ones the restore put back, the only ones its Undo touches.
    pub fn save_restore_undo(&mut self, thread_id: &str, seq: i64, commit: &str, files: Option<&[String]>) -> Result<String> {
        let token = uuid::Uuid::new_v4().to_string();
        let events: Vec<SavedEventRow> = self
            .conn
            .prepare_cached(
                "SELECT e.*, p.event_key, p.active FROM events e
                 LEFT JOIN provider_history_events p ON p.event_seq = e.seq
                 WHERE e.thread_id = ? AND e.seq > ? ORDER BY e.seq",
            )?
            .query_map(params![thread_id, seq], |row| {
                Ok(SavedEventRow {
                    seq: row.get("seq")?,
                    thread_id: row.get("thread_id")?,
                    at: row.get("at")?,
                    payload: row.get("payload")?,
                    event_key: row.get("event_key")?,
                    active: row.get("active")?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let checkpoints: Vec<SavedCheckpointRow> = self
            .conn
            .prepare_cached("SELECT * FROM checkpoints WHERE thread_id = ? AND seq > ? ORDER BY seq")?
            .query_map(params![thread_id, seq], |row| {
                Ok(SavedCheckpointRow {
                    id: row.get("id")?,
                    thread_id: row.get("thread_id")?,
                    seq: row.get("seq")?,
                    commit_sha: row.get("commit_sha")?,
                    label: row.get("label")?,
                    created_at: row.get("created_at")?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let events_json = serde_json::to_string(&events)?;
        let checkpoints_json = serde_json::to_string(&checkpoints)?;
        let files_json = files.map(serde_json::to_string).transpose()?;
        self.tx(|store| {
            store.conn.execute("DELETE FROM restore_undos WHERE thread_id = ?", [thread_id])?;
            store.conn.execute(
                "INSERT INTO restore_undos
                   (token, thread_id, checkpoint_seq, snapshot_commit, events_json, checkpoints_json, files_json)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![token, thread_id, seq, commit, events_json, checkpoints_json, files_json],
            )?;
            store.truncate_after(thread_id, seq)?;
            store.conn.execute(
                "UPDATE threads SET restore_context_pending = 1,
                   restored_at = MAX(COALESCE(restored_at, 0), ?) WHERE id = ?",
                params![now_ms(), thread_id],
            )?;
            Ok(())
        })?;
        Ok(token)
    }

    /// What a restore replaced; `files` when it put back only those.
    pub fn restore_undo(&self, thread_id: &str, token: &str) -> Result<Option<RestoreUndo>> {
        let row: Option<(String, Option<String>)> = self
            .conn
            .prepare_cached("SELECT snapshot_commit, files_json FROM restore_undos WHERE thread_id = ? AND token = ?")?
            .query_row(params![thread_id, token], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((commit, files)) = row else { return Ok(None) };
        let files = files.map(|files| serde_json::from_str::<Vec<String>>(&files)).transpose()?;
        Ok(Some(RestoreUndo { commit, files }))
    }

    /// Put back the exact event and checkpoint rows removed by the latest restore.
    pub fn apply_restore_undo(&mut self, thread_id: &str, token: &str) -> Result<()> {
        let row: Option<(i64, String, String)> = self
            .conn
            .prepare_cached("SELECT checkpoint_seq, events_json, checkpoints_json FROM restore_undos WHERE thread_id = ? AND token = ?")?
            .query_row(params![thread_id, token], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?;
        let Some((checkpoint_seq, events_json, checkpoints_json)) = row else {
            return Err(StoreError::RestoreUndoGone);
        };
        if self.last_seq(thread_id)? > checkpoint_seq {
            return Err(StoreError::RestoreUndoAfterContinue);
        }
        let events: Vec<SavedEventRow> = serde_json::from_str(&events_json)?;
        let checkpoints: Vec<SavedCheckpointRow> = serde_json::from_str(&checkpoints_json)?;
        self.tx(|store| {
            store.delete_saved_replay(thread_id)?;
            store.forget_replay(thread_id);
            for event in &events {
                store.conn.execute(
                    "INSERT INTO events (seq, thread_id, at, payload) VALUES (?, ?, ?, ?)",
                    params![event.seq, event.thread_id, event.at, event.payload],
                )?;
                if let Some(key) = &event.event_key {
                    let active = event.active.unwrap_or(1);
                    store.conn.execute(
                        "INSERT INTO provider_history_events (thread_id, event_key, event_seq, active) VALUES (?, ?, ?, ?)",
                        params![event.thread_id, key, event.seq, active],
                    )?;
                    if active == 0 {
                        continue;
                    }
                }
                store.index_restored_event(event.seq, &event.thread_id, event.at, &event.payload)?;
            }
            for checkpoint in &checkpoints {
                store.conn.execute(
                    "INSERT INTO checkpoints (id, thread_id, seq, commit_sha, label, created_at) VALUES (?, ?, ?, ?, ?, ?)",
                    params![
                        checkpoint.id,
                        checkpoint.thread_id,
                        checkpoint.seq,
                        checkpoint.commit_sha,
                        checkpoint.label,
                        checkpoint.created_at
                    ],
                )?;
            }
            store.conn.execute("DELETE FROM restore_undos WHERE token = ?", [token])?;
            store.conn.execute("UPDATE threads SET restore_context_pending = 1 WHERE id = ?", [thread_id])?;
            Ok(())
        })
    }

    // ---- sub-agent runs -------------------------------------------------------

    pub fn add_subagent_run(&self, run: &StoredSubagentRun) -> Result<()> {
        subagent_runs::add(&self.conn, run)
    }

    pub fn update_subagent_run(&self, item_id: &str, change: &SubagentRunChange) -> Result<()> {
        subagent_runs::update(&self.conn, item_id, change)
    }

    pub fn subagent_run(&self, item_id: &str) -> Result<Option<StoredSubagentRun>> {
        subagent_runs::get(&self.conn, item_id)
    }

    pub fn subagent_run_for_thread(&self, thread_id: &str) -> Result<Option<StoredSubagentRun>> {
        subagent_runs::for_thread(&self.conn, thread_id)
    }

    pub fn reopen_subagent_run(&self, item_id: &str, follow_up: Option<&str>) -> Result<()> {
        subagent_runs::reopen(&self.conn, item_id, follow_up)
    }

    /// A chat's runs, newest first.
    pub fn subagent_runs_of(&self, parent_thread_id: &str) -> Result<Vec<StoredSubagentRun>> {
        subagent_runs::of_parent(&self.conn, parent_thread_id)
    }

    // ---- maintenance ------------------------------------------------------------

    pub fn history_storage(&self) -> Result<HistoryStorage> {
        let count = |sql: &str| -> Result<i64> { Ok(self.conn.query_row(sql, [], |row| row.get(0))?) };
        let size = |file: &Path| -> u64 { std::fs::metadata(file).map_or(0, |meta| meta.len()) };
        let memory = self.location.as_os_str() == ":memory:";
        let mut wal = self.location.clone().into_os_string();
        wal.push("-wal");
        Ok(HistoryStorage {
            database_bytes: if memory { 0 } else { size(&self.location) },
            wal_bytes: if memory { 0 } else { size(Path::new(&wal)) },
            reclaimable_bytes: count("SELECT freelist_count FROM pragma_freelist_count")?
                * count("SELECT page_size FROM pragma_page_size")?,
            threads: count("SELECT count(*) FROM threads")?,
            closed_threads: count("SELECT count(*) FROM threads WHERE closed_at IS NOT NULL")?,
            events: count(if self.thread_deletes.pending().is_empty() {
                "SELECT count(*) FROM events"
            } else {
                "SELECT count(*) FROM events WHERE thread_id NOT IN (SELECT thread_id FROM thread_deletions)"
            })?,
        })
    }

    pub fn export_history(&mut self, destination: &Path) -> Result<()> {
        self.tx(|store| store.write_history_archive(destination, None))
    }

    /// No automatic retention: the exact closed chats a cleanup would remove.
    pub fn history_cleanup_candidates(&self, before: i64) -> Result<Vec<String>> {
        if before <= 0 {
            return Err(StoreError::InvalidCleanupDate);
        }
        self.strings(
            "SELECT id FROM threads WHERE closed_at < ? AND worktree_path IS NULL ORDER BY closed_at, id",
            [before],
        )
    }

    /// Archives, then deletes, closed chats from before `before`. Returns how many.
    pub fn prune_history(&mut self, before: i64, archive: &Path) -> Result<usize> {
        let mut closed = 0;
        let mut ids: Vec<String> = Vec::new();
        self.tx(|store| {
            let candidates = store.history_cleanup_candidates(before)?;
            closed = candidates.len();
            // A chat's sub-agents go with it.
            let mut seen = std::collections::HashSet::new();
            for id in &candidates {
                for each in std::iter::once(id.clone()).chain(store.owned_thread_ids(id)?) {
                    if seen.insert(each.clone()) {
                        ids.push(each);
                    }
                }
            }
            let mut sessions = Vec::new();
            for id in &candidates {
                if let Some(thread) = store.thread(id)?.filter(|thread| !thread.ephemeral) {
                    sessions.push((
                        id.clone(),
                        thread.provider.to_string(),
                        thread.provider_session_id.clone().unwrap_or_else(|| thread.id.clone()),
                    ));
                }
            }
            // The archive is flushed while the transaction still holds the selected state.
            store.write_history_archive(archive, Some(&ids))?;
            store.delete_search_rows(&ids)?;
            for id in &ids {
                for table in
                    ["events", "checkpoints", "restore_undos", "diff_decisions", "design_runs", "history_keys", "history_state_events"]
                {
                    store.conn.prepare_cached(&format!("DELETE FROM {table} WHERE thread_id = ?"))?.execute([id])?;
                }
                subagent_runs::delete_for(&store.conn, id)?;
                store.conn.prepare_cached("DELETE FROM threads WHERE id = ?")?.execute([id])?;
            }
            // After the deletes: a session another remaining chat runs on is still that chat's.
            let now = now_ms();
            for (id, provider, session) in sessions {
                store.conn.execute(
                    "INSERT INTO left_provider_sessions (provider, session_id, thread_id, left_at)
                     SELECT ?, ?, ?, ? WHERE NOT EXISTS (
                       SELECT 1 FROM threads WHERE provider = ? AND COALESCE(provider_session_id, id) = ?)
                     ON CONFLICT(provider, session_id) DO NOTHING",
                    params![provider, session, id, now, provider, session],
                )?;
            }
            Ok(())
        })?;
        for id in &ids {
            self.ephemeral_threads.remove(id);
            self.history_delta_runs.remove(id);
            self.forget_replay(id);
            self.cache_thread(id, None);
        }
        self.search_revision += 1;
        self.search_snapshots.clear();
        self.queued_thread_ids_cache = None;
        self.invalidate_sidebar_threads();
        Ok(closed)
    }

    /// Remove streamed fragments a later completed event of the same item holds in
    /// full. Delta-first recovery sequences and imported provider records stay exact.
    pub fn fold_completed_item_deltas(&mut self) -> Result<usize> {
        self.conn.execute_batch("PRAGMA foreign_keys = OFF")?;
        let result = self.tx(|store| {
            store.conn.execute_batch(
                "CREATE TEMP TABLE fold_item_events AS
                 SELECT seq, thread_id,
                        json_extract(payload, '$.type') AS type,
                        COALESCE(json_extract(payload, '$.item.id'), json_extract(payload, '$.itemId'))
                          AS item_id,
                        COALESCE(json_extract(payload, '$.item.text'), '') <> '' AS has_text
                 FROM (
                   SELECT seq, thread_id, CASE WHEN json_valid(payload) THEN payload END AS payload
                   FROM events
                 )
                 WHERE json_extract(payload, '$.type') IN ('item.started', 'item.completed', 'item.delta');
                 CREATE TEMP TABLE fold_item_bounds AS
                 SELECT thread_id, item_id,
                        MIN(CASE WHEN type = 'item.started' THEN seq END) AS started_seq,
                        MIN(CASE WHEN type = 'item.delta' THEN seq END) AS first_delta_seq,
                        MAX(CASE WHEN type = 'item.completed' AND has_text THEN seq END) AS completed_seq
                 FROM fold_item_events
                 GROUP BY thread_id, item_id;
                 CREATE INDEX temp.fold_item_bounds_item ON fold_item_bounds (thread_id, item_id);",
            )?;
            let removed = store.conn.execute(
                "DELETE FROM events WHERE seq IN (
                   SELECT fragment.seq
                   FROM fold_item_events AS fragment
                   JOIN fold_item_bounds AS bounds
                     ON bounds.thread_id = fragment.thread_id AND bounds.item_id = fragment.item_id
                   WHERE fragment.type = 'item.delta'
                     AND bounds.started_seq < bounds.first_delta_seq
                     AND fragment.seq < bounds.completed_seq
                     AND NOT EXISTS (
                       SELECT 1 FROM provider_history_events AS provider
                       WHERE provider.event_seq = fragment.seq
                     )
                 )",
                [],
            )?;
            store.conn.execute_batch("DROP TABLE temp.fold_item_events; DROP TABLE temp.fold_item_bounds")?;
            Ok(removed)
        });
        self.conn.execute_batch("PRAGMA foreign_keys = ON")?;
        result
    }

    /// Explicit maintenance only; VACUUM is never on the streaming path.
    pub fn reclaim_history_space(&self) -> Result<()> {
        self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        self.conn.execute_batch("VACUUM")?;
        self.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    /// JSON lines: a header, then `{table, row}` per row. A failed write removes
    /// the partial file; the file is created exclusively and fsynced.
    fn write_history_archive(&self, destination: &Path, ids: Option<&[String]>) -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(destination)?;
        let mut writer = std::io::BufWriter::new(file);
        let outcome = (|| -> Result<()> {
            let mut write = |value: &serde_json::Value| -> Result<()> {
                writer.write_all(crate::json::to_string(value)?.as_bytes())?;
                writer.write_all(b"\n")?;
                Ok(())
            };
            write(&serde_json::json!({
                "format": "tastecode-history",
                "version": 2,
                "exportedAt": now_ms(),
                "checkpointNamespace": self.checkpoint_namespace,
            }))?;
            for table in ARCHIVED_TABLES {
                let key = if table == "threads" { "id" } else { "thread_id" };
                let rows: Vec<serde_json::Map<String, serde_json::Value>> = match ids {
                    Some(ids) => {
                        let mut statement = self.conn.prepare(&format!("SELECT * FROM {table} WHERE {key} = ?"))?;
                        let mut rows = Vec::new();
                        for id in ids {
                            rows.extend(statement.query_map([id], row_to_json)?.collect::<Result<Vec<_>, _>>()?);
                        }
                        rows
                    }
                    None => {
                        // A deleted chat's rows still being removed are not history any more.
                        let kept = if table == "threads" || table == "provider_history" || !self.thread_deletes.available {
                            ""
                        } else {
                            " WHERE thread_id NOT IN (SELECT thread_id FROM thread_deletions)"
                        };
                        let mut statement = self.conn.prepare(&format!("SELECT * FROM {table}{kept}"))?;
                        statement.query_map([], row_to_json)?.collect::<Result<Vec<_>, _>>()?
                    }
                };
                for row in rows {
                    write(&serde_json::json!({ "table": table, "row": row }))?;
                }
            }
            let runs: Vec<serde_json::Map<String, serde_json::Value>> = match ids {
                Some(ids) => {
                    let mut statement = self.conn.prepare("SELECT * FROM subagent_runs WHERE parent_thread_id = ? OR thread_id = ?")?;
                    let mut written = std::collections::HashSet::new();
                    let mut rows = Vec::new();
                    for id in ids {
                        for row in statement.query_map([id, id], row_to_json)?.collect::<Result<Vec<_>, _>>()? {
                            let item = row.get("item_id").and_then(|value| value.as_str()).unwrap_or_default().to_owned();
                            if written.insert(item) {
                                rows.push(row);
                            }
                        }
                    }
                    rows
                }
                None => self.conn.prepare("SELECT * FROM subagent_runs")?.query_map([], row_to_json)?.collect::<Result<_, _>>()?,
            };
            for row in runs {
                write(&serde_json::json!({ "table": "subagent_runs", "row": row }))?;
            }
            writer.flush()?;
            writer.get_ref().sync_all()?;
            Ok(())
        })();
        if outcome.is_err() {
            let _ = std::fs::remove_file(destination);
        }
        outcome
    }
}
