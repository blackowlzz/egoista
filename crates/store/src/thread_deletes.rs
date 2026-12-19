//! Port of `thread-deletes.ts`: removes what deleted chats leave behind, in
//! bounded transactions. A chat's own row and every small per-chat row go at
//! once; its event log and the rows built from it stay under a mark in
//! `thread_deletions` and go here. Every step deletes by chat id, so a step that
//! ran before a crash finds nothing when it runs again.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;

/// Rows there is one or a few of per chat; they go with the chat's own row.
pub const THREAD_ROW_TABLES: [&str; 8] = [
    "thread_replay_snapshots",
    "thread_runtime_state",
    "thread_approvals",
    "thread_settings",
    "recovery_errors",
    "queued_turns",
    "restore_undos",
    "design_runs",
];

/// What the batches remove, in this order: rows that name the chat before its events.
pub const THREAD_DELETE_STEP_TABLES: [&str; 11] = [
    "recovery_lifecycles",
    "user_submission_items",
    "usage_events",
    "inbox_events",
    "turn_diff_events",
    "queued_turn_events",
    "events",
    "checkpoints",
    "diff_decisions",
    "history_keys",
    "history_state_events",
];

/// What one transaction may remove, in cost units.
pub const THREAD_DELETE_TURN_BUDGET: i64 = 4_000;
const SEARCH_WINDOW: i64 = 20_000;
const SEARCH_WINDOW_COST: i64 = 400;
const SEARCH_ROW_COST: i64 = 3;

#[derive(Clone, Debug)]
struct Job {
    ids: Vec<String>,
    /// The chat whose rows `step` deletes; `ids.len()` once only the search pass is left.
    index: usize,
    /// The next step for that chat; -1 once the search pass is done too.
    step: i64,
    search: Option<(i64, i64)>,
}

fn new_job(ids: Vec<String>) -> Job {
    Job { ids, index: 0, step: 0, search: None }
}

fn step_cost(table: &str) -> i64 {
    match table {
        "events" => 4,
        "recovery_lifecycles" => 2,
        _ => 1,
    }
}

fn run_step(db: &Connection, table: &str, thread_id: &str, limit: i64) -> Result<i64> {
    let removed = match table {
        "events" => {
            // Search rows carry their event's seq as rowid.
            db.prepare_cached(
                "DELETE FROM session_search
                 WHERE rowid IN (SELECT seq FROM events WHERE thread_id = ? ORDER BY seq LIMIT ?)
                   AND thread_id = ?",
            )?
            .execute(params![thread_id, limit, thread_id])?;
            db.prepare_cached(
                "DELETE FROM events
                 WHERE seq IN (SELECT seq FROM events WHERE thread_id = ? ORDER BY seq LIMIT ?)",
            )?
            .execute(params![thread_id, limit])?
        }
        "history_keys" => db
            .prepare_cached(
                "DELETE FROM history_keys WHERE thread_id = ? AND (key) IN
                   (SELECT key FROM history_keys WHERE thread_id = ? LIMIT ?)",
            )?
            .execute(params![thread_id, thread_id, limit])?,
        "history_state_events" => db
            .prepare_cached(
                "DELETE FROM history_state_events WHERE thread_id = ? AND (type, seq) IN
                   (SELECT type, seq FROM history_state_events WHERE thread_id = ? LIMIT ?)",
            )?
            .execute(params![thread_id, thread_id, limit])?,
        table => db
            .prepare_cached(&format!(
                "DELETE FROM {table} WHERE rowid IN
                   (SELECT rowid FROM {table} WHERE thread_id = ? LIMIT ?)"
            ))?
            .execute(params![thread_id, limit])?,
    };
    Ok(removed as i64)
}

pub(crate) fn table_exists(db: &Connection, name: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?")?
        .query_row([name], |_| Ok(()))
        .optional()?
        .is_some())
}

#[derive(Debug, Default)]
pub struct ThreadDeletes {
    pending: HashSet<String>,
    jobs: Vec<Job>,
    search_content: bool,
    /// False when the table could not be created: deletes then run as one transaction.
    pub available: bool,
}

impl ThreadDeletes {
    pub fn new(db: &Connection) -> Result<Self> {
        let available = table_exists(db, "thread_deletions")?;
        let search_content = table_exists(db, "session_search_content")?;
        let mut deletes = Self { pending: HashSet::new(), jobs: Vec::new(), search_content, available };
        if !available {
            return Ok(deletes);
        }
        // A chat row under a marked id was written by a build that did not know
        // the mark: what is there is a live chat, and the mark must not delete it.
        let _ = db.execute_batch("DELETE FROM thread_deletions WHERE thread_id IN (SELECT id FROM threads)");
        let mut statement =
            db.prepare("SELECT thread_id FROM thread_deletions WHERE thread_id NOT IN (SELECT id FROM threads)")?;
        let ids = statement.query_map([], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        deletes.pending.extend(ids);
        if !deletes.pending.is_empty() {
            deletes.jobs.push(new_job(deletes.pending.iter().cloned().collect()));
        }
        Ok(deletes)
    }

    /// Chats whose rows are still being deleted. Empty nearly always.
    pub fn pending(&self) -> &HashSet<String> {
        &self.pending
    }

    pub fn is_pending(&self, thread_id: &str) -> bool {
        !self.pending.is_empty() && self.pending.contains(thread_id)
    }

    pub fn has_work(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Inside the transaction that deletes the chats' own rows.
    pub fn mark(&self, db: &Connection, ids: &[String], at: i64) -> Result<()> {
        let mut mark = db.prepare_cached(
            "INSERT INTO thread_deletions (thread_id, marked_at) VALUES (?, ?)
             ON CONFLICT (thread_id) DO NOTHING",
        )?;
        for id in ids {
            mark.execute(params![id, at])?;
        }
        Ok(())
    }

    /// After that transaction committed. A chat already being deleted keeps its place.
    pub fn enqueue(&mut self, ids: &[String]) {
        let fresh: Vec<String> = ids.iter().filter(|id| !self.pending.contains(*id)).cloned().collect();
        if fresh.is_empty() {
            return;
        }
        self.pending.extend(fresh.iter().cloned());
        self.jobs.push(new_job(fresh));
    }

    fn unmark(db: &Connection, ids: &[String]) -> Result<()> {
        db.prepare_cached("DELETE FROM thread_deletions WHERE thread_id IN (SELECT value FROM json_each(?))")?
            .execute([serde_json::to_string(ids)?])?;
        Ok(())
    }

    /// One transaction of at most `budget` cost units. Whether work is left.
    pub fn run_turn(&mut self, db: &Connection, budget: i64) -> Result<bool> {
        if self.jobs.is_empty() {
            return Ok(false);
        }
        let mut finished: Vec<String> = Vec::new();
        db.execute_batch("BEGIN IMMEDIATE")?;
        let outcome = (|| -> Result<()> {
            let mut left = budget;
            while left > 0 && !self.jobs.is_empty() {
                let mut job = self.jobs[0].clone();
                left -= self.advance(db, &mut job, left)?;
                if job.index == job.ids.len() && job.search.is_none() && job.step < 0 {
                    if self.available {
                        Self::unmark(db, &job.ids)?;
                    }
                    finished.extend(job.ids.iter().cloned());
                    self.jobs.remove(0);
                } else {
                    self.jobs[0] = job;
                }
            }
            db.execute_batch("COMMIT")?;
            Ok(())
        })();
        if let Err(error) = outcome {
            // Every step deletes by chat id: start over from the marks.
            self.jobs = if self.pending.is_empty() {
                Vec::new()
            } else {
                vec![new_job(self.pending.iter().cloned().collect())]
            };
            let _ = db.execute_batch("ROLLBACK");
            return Err(error);
        }
        for id in finished {
            self.pending.remove(&id);
        }
        Ok(!self.jobs.is_empty())
    }

    /// Deletes what one chat left, at once: a new chat is taking its id.
    pub fn finish_now(&mut self, db: &Connection, thread_id: &str) -> Result<()> {
        // The mark on disk decides: a rolled-back transaction brought the mark back.
        let marked = self.available
            && db
                .prepare_cached("SELECT 1 FROM thread_deletions WHERE thread_id = ?")?
                .query_row([thread_id], |_| Ok(()))
                .optional()?
                .is_some();
        if !self.pending.contains(thread_id) && !marked {
            return Ok(());
        }
        let ids = vec![thread_id.to_owned()];
        db.execute_batch("SAVEPOINT thread_delete_now")?;
        let outcome = (|| -> Result<()> {
            for table in THREAD_DELETE_STEP_TABLES {
                run_step(db, table, thread_id, -1)?;
            }
            db.prepare_cached("DELETE FROM session_search WHERE thread_id IN (SELECT value FROM json_each(?))")?
                .execute([serde_json::to_string(&ids)?])?;
            if self.available {
                Self::unmark(db, &ids)?;
            }
            db.execute_batch("RELEASE thread_delete_now")?;
            Ok(())
        })();
        if let Err(error) = outcome {
            let _ = db.execute_batch("ROLLBACK TO thread_delete_now");
            let _ = db.execute_batch("RELEASE thread_delete_now");
            return Err(error);
        }
        self.pending.remove(thread_id);
        self.jobs = if self.pending.is_empty() {
            Vec::new()
        } else {
            vec![new_job(self.pending.iter().cloned().collect())]
        };
        Ok(())
    }

    /// Runs `job` within `budget`; returns the cost it used.
    fn advance(&self, db: &Connection, job: &mut Job, budget: i64) -> Result<i64> {
        if job.index < job.ids.len() {
            let table = THREAD_DELETE_STEP_TABLES[job.step as usize];
            let cost = step_cost(table);
            let limit = (budget / cost).max(1);
            let removed = run_step(db, table, &job.ids[job.index], limit)?;
            if removed < limit {
                job.step += 1;
                if job.step as usize == THREAD_DELETE_STEP_TABLES.len() {
                    job.step = 0;
                    job.index += 1;
                }
            }
            // A statement that removed nothing still costs something.
            return Ok(removed.max(1) * cost);
        }
        if job.step < 0 {
            return Ok(0);
        }
        let ids = serde_json::to_string(&job.ids)?;
        if !self.search_content {
            db.prepare_cached("DELETE FROM session_search WHERE thread_id IN (SELECT value FROM json_each(?))")?
                .execute([&ids])?;
            job.step = -1;
            return Ok(budget);
        }
        let (after, end) = match job.search {
            Some(window) => window,
            None => {
                let end: Option<i64> =
                    db.prepare_cached("SELECT MAX(id) AS id FROM session_search_content")?.query_row([], |row| row.get(0))?;
                (0, end.unwrap_or(0))
            }
        };
        let limit = ((budget - SEARCH_WINDOW_COST) / SEARCH_ROW_COST).max(1);
        let until = after + SEARCH_WINDOW;
        let found: Vec<i64> = db
            .prepare_cached(
                "SELECT id FROM session_search_content
                 WHERE id > ? AND id <= ? AND c0 IN (SELECT value FROM json_each(?))
                 ORDER BY id LIMIT ?",
            )?
            .query_map(params![after, until, ids, limit], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        if !found.is_empty() {
            db.prepare_cached(
                "DELETE FROM session_search
                 WHERE rowid IN (SELECT value FROM json_each(?))
                   AND thread_id IN (SELECT value FROM json_each(?))",
            )?
            .execute(params![serde_json::to_string(&found)?, ids])?;
        }
        let next = if found.len() as i64 == limit { *found.last().unwrap_or(&until) } else { until };
        if next >= end {
            job.search = None;
            job.step = -1;
        } else {
            job.search = Some((next, end));
        }
        Ok(SEARCH_WINDOW_COST + found.len() as i64 * SEARCH_ROW_COST)
    }
}
