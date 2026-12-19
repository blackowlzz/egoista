//! Projects, threads, their lifecycle, provider history links and deletes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use egoista_contracts::{ProviderId, ThreadLifecycle, ThreadLifecycleReason};
use rusqlite::{OptionalExtension, Row, params};

use super::{
    HISTORY_INDEX_COMPLETE_KEY, THREAD_CACHE_LIMIT, Store, StoreError, active_lifecycle, int_column, now_ms,
    to_active_lifecycle, to_provider_id, to_thread_lifecycle,
};
use crate::error::Result;
use crate::store::types::*;
use crate::subagent_runs;
use crate::thread_deletes::{THREAD_DELETE_TURN_BUDGET, THREAD_ROW_TABLES};

/// A text column an older table may not have yet reads as absent.
fn optional_text(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<String>> {
    match row.get(name) {
        Err(rusqlite::Error::InvalidColumnName(_)) => Ok(None),
        other => other,
    }
}

fn to_project(row: &Row<'_>) -> rusqlite::Result<StoredProject> {
    Ok(StoredProject {
        path: row.get("path")?,
        name: row.get("name")?,
        pinned: int_column(row, "pinned")? == Some(1),
        created_at: int_column(row, "created_at")?.unwrap_or(0),
    })
}

pub(crate) fn to_thread(row: &Row<'_>) -> rusqlite::Result<Option<StoredThread>> {
    // Null timestamps (rows migrated before these columns existed) must not become garbage.
    let lifecycle = to_thread_lifecycle(row)?;
    let provider: String = row.get("provider")?;
    let Some(provider) = to_provider_id(&provider) else { return Ok(None) };
    let continued_changes: Option<String> = optional_text(row, "continued_changes")?;
    Ok(Some(StoredThread {
        id: row.get("id")?,
        project_path: row.get("project_path")?,
        provider,
        agent: optional_text(row, "agent")?,
        connection_id: optional_text(row, "connection_id")?,
        account_id: optional_text(row, "account_id")?,
        provider_session_id: optional_text(row, "provider_session_id")?,
        title: row.get("title")?,
        pinned: int_column(row, "pinned")? == Some(1),
        created_at: int_column(row, "created_at")?.unwrap_or(0),
        closed_at: int_column(row, "closed_at")?,
        worktree_path: optional_text(row, "worktree_path")?,
        worktree_branch: optional_text(row, "worktree_branch")?,
        lifecycle,
        unread: int_column(row, "unread")? == Some(1),
        last_active_at: int_column(row, "last_active_at")?.unwrap_or(0),
        ephemeral: int_column(row, "ephemeral")? == Some(1),
        parent_thread_id: optional_text(row, "parent_thread_id")?,
        owner_thread_id: optional_text(row, "owner_thread_id")?,
        continued_from: optional_text(row, "continued_from")?,
        continued_changes: match continued_changes.as_deref() {
            Some("carried") => Some(ContinuedChanges::Carried),
            Some("kept") => Some(ContinuedChanges::Kept),
            _ => None,
        },
    }))
}

fn to_sidebar_thread(row: &Row<'_>) -> rusqlite::Result<Option<StoredSidebarThread>> {
    let provider: String = row.get("provider")?;
    // A thread this build cannot attribute has no honest place in the sidebar.
    let Some(provider) = to_provider_id(&provider) else { return Ok(None) };
    let model: Option<String> = row.get("settings_model")?;
    Ok(Some(StoredSidebarThread {
        id: row.get("id")?,
        project_path: row.get("project_path")?,
        provider,
        agent: optional_text(row, "agent")?,
        connection_id: optional_text(row, "connection_id")?,
        account_id: optional_text(row, "account_id")?,
        title: row.get("title")?,
        pinned: int_column(row, "pinned")? == Some(1),
        created_at: int_column(row, "created_at")?.unwrap_or(0),
        closed_at: int_column(row, "closed_at")?,
        worktree_path: optional_text(row, "worktree_path")?,
        worktree_branch: optional_text(row, "worktree_branch")?,
        lifecycle: to_thread_lifecycle(row)?,
        unread: int_column(row, "unread")? == Some(1),
        continued_from: optional_text(row, "continued_from")?,
        model: model.filter(|model| !model.is_empty()),
        last_active_at: int_column(row, "last_active_at")?.unwrap_or(0),
    }))
}

fn base_name(path: &str) -> String {
    Path::new(path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_owned())
}

impl Store {
    // ---- projects ----------------------------------------------------------

    /// Adding a project twice must not wipe the name the user gave it.
    pub fn add_project(&mut self, project_path: &str, name: Option<&str>) -> Result<StoredProject> {
        if let Some(retained) = self.project_cache.get(project_path) {
            return Ok(retained.clone());
        }
        let project = StoredProject {
            path: project_path.to_owned(),
            name: name.map_or_else(|| base_name(project_path), str::to_owned),
            pinned: false,
            created_at: now_ms(),
        };
        let inserted = self
            .conn
            .prepare_cached(
                "INSERT INTO projects (path, name, pinned, created_at) VALUES (?, ?, 0, ?)
                 ON CONFLICT (path) DO NOTHING",
            )?
            .execute(params![project.path, project.name, project.created_at])?;
        if inserted > 0 {
            self.projects_cache = None;
            self.project_cache.insert(project_path.to_owned(), project.clone());
            return Ok(project);
        }
        Ok(self.project(project_path)?.unwrap_or(project))
    }

    pub fn set_project_pinned(&mut self, project_path: &str, pinned: bool) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE projects SET pinned = ? WHERE path = ?")?
            .execute(params![pinned as i64, project_path])?;
        self.projects_cache = None;
        if let Some(retained) = self.project_cache.get_mut(project_path) {
            retained.pinned = pinned;
        }
        Ok(())
    }

    pub fn project(&mut self, project_path: &str) -> Result<Option<StoredProject>> {
        if let Some(retained) = self.project_cache.get(project_path) {
            return Ok(Some(retained.clone()));
        }
        let project = self
            .conn
            .prepare_cached("SELECT * FROM projects WHERE path = ?")?
            .query_row([project_path], to_project)
            .optional()?;
        if let Some(project) = &project {
            self.project_cache.insert(project_path.to_owned(), project.clone());
        }
        Ok(project)
    }

    /// Oldest first. The list is shared until a project changes.
    pub fn projects(&mut self) -> Result<Arc<Vec<StoredProject>>> {
        if let Some(cached) = &self.projects_cache {
            return Ok(cached.clone());
        }
        let projects = self
            .conn
            .prepare_cached("SELECT * FROM projects ORDER BY created_at")?
            .query_map([], to_project)?
            .collect::<Result<Vec<_>, _>>()?;
        for project in &projects {
            self.project_cache.insert(project.path.clone(), project.clone());
        }
        let projects = Arc::new(projects);
        self.projects_cache = Some(projects.clone());
        Ok(projects)
    }

    pub fn rename_project(&mut self, project_path: &str, name: &str) -> Result<()> {
        self.conn.prepare_cached("UPDATE projects SET name = ? WHERE path = ?")?.execute(params![name, project_path])?;
        self.projects_cache = None;
        if let Some(retained) = self.project_cache.get_mut(project_path) {
            retained.name = name.to_owned();
        }
        Ok(())
    }

    /// Hides the project from the sidebar. Re-adding it restores its chat history.
    pub fn remove_project(&mut self, project_path: &str) -> Result<()> {
        self.conn.prepare_cached("DELETE FROM projects WHERE path = ?")?.execute([project_path])?;
        self.projects_cache = None;
        self.project_cache.remove(project_path);
        Ok(())
    }

    // ---- thread cache ------------------------------------------------------

    pub(crate) fn cache_thread(&mut self, id: &str, thread: Option<StoredThread>) {
        if thread.is_none() {
            self.started_this_run.remove(id);
            self.fallback_titled_this_run.remove(id);
        }
        if !self.thread_cache.contains_key(id) && self.thread_cache.len() >= THREAD_CACHE_LIMIT {
            self.thread_cache.shift_remove_index(0);
        }
        self.thread_cache.insert(id.to_owned(), thread);
    }

    pub(crate) fn update_cached_thread(&mut self, id: &str, update: impl FnOnce(&mut StoredThread)) {
        match self.thread_cache.get_mut(id) {
            None => {}
            // A successful mutation proves that a previously missing row now exists.
            Some(None) => {
                self.thread_cache.shift_remove(id);
            }
            Some(Some(thread)) => update(thread),
        }
    }

    pub(crate) fn invalidate_sidebar_threads(&mut self) {
        self.sidebar.pending = None;
        self.sidebar.threads = None;
        self.sidebar.indexes = None;
    }

    fn flush_pending_sidebar_threads(&mut self) {
        if let Some(pending) = self.sidebar.pending.take() {
            self.sidebar.threads = Some(Arc::new(pending));
        }
    }

    /// Copy-on-write: a snapshot handed out earlier never changes under its reader.
    pub(crate) fn update_sidebar_thread(&mut self, id: &str, update: impl FnOnce(&mut StoredSidebarThread)) {
        let (Some(threads), Some(index)) =
            (&self.sidebar.threads, self.sidebar.indexes.as_ref().and_then(|indexes| indexes.get(id).copied()))
        else {
            return;
        };
        let current = match &self.sidebar.pending {
            Some(pending) => pending.get(index),
            None => threads.get(index),
        };
        let Some(current) = current else {
            self.invalidate_sidebar_threads();
            return;
        };
        let mut next = current.clone();
        update(&mut next);
        if next == *current {
            return;
        }
        let pending = self.sidebar.pending.get_or_insert_with(|| threads.as_ref().clone());
        pending[index] = next;
    }

    // ---- threads -----------------------------------------------------------

    pub fn add_thread(&mut self, thread: NewThread) -> Result<StoredThread> {
        let created_at = thread.created_at.unwrap_or_else(now_ms);
        // A chat deleted moments ago may still have rows under this id.
        self.thread_deletes.finish_now(&self.conn, &thread.id)?;
        self.conn
            .prepare_cached(
                "INSERT INTO threads
                  (id, project_path, provider, agent, connection_id, account_id, provider_session_id, title,
                    created_at, worktree_path, worktree_branch,
                    lifecycle_state, keep_active, unread, last_active_at, ephemeral, parent_thread_id,
                    owner_thread_id, continued_from, continue_context_pending, continued_changes)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', 0, 0, ?, ?, ?, ?, ?, ?, ?)",
            )?
            .execute(params![
                thread.id,
                thread.project_path,
                thread.provider.to_string(),
                thread.agent,
                thread.connection_id,
                thread.account_id,
                thread.provider_session_id,
                thread.title,
                created_at,
                thread.worktree_path,
                thread.worktree_branch,
                created_at,
                thread.ephemeral as i64,
                thread.parent_thread_id,
                thread.owner_thread_id,
                thread.continued_from,
                // The earlier conversation goes with the first prompt.
                thread.continued_from.is_some() as i64,
                thread.continued_changes.map(|changes| match changes {
                    ContinuedChanges::Carried => "carried",
                    ContinuedChanges::Kept => "kept",
                }),
            ])?;
        // A delta of a deleted chat under this id may have landed after its delete.
        self.history_delta_runs.remove(&thread.id);
        // A new thread's index covers every row it will ever have.
        if !self.exists("SELECT 1 FROM events WHERE thread_id = ? LIMIT 1", [&thread.id])? {
            self.mark_history_indexed(&thread.id)?;
        }
        if thread.ephemeral {
            self.ephemeral_threads.insert(thread.id.clone());
        }
        self.invalidate_sidebar_threads();
        let stored = StoredThread {
            id: thread.id,
            project_path: thread.project_path,
            provider: thread.provider,
            agent: thread.agent,
            connection_id: thread.connection_id,
            account_id: thread.account_id,
            provider_session_id: thread.provider_session_id,
            title: thread.title,
            pinned: false,
            created_at,
            closed_at: None,
            worktree_path: thread.worktree_path,
            worktree_branch: thread.worktree_branch,
            lifecycle: active_lifecycle(false, None),
            unread: false,
            last_active_at: created_at,
            ephemeral: thread.ephemeral,
            parent_thread_id: thread.parent_thread_id,
            owner_thread_id: thread.owner_thread_id,
            continued_from: thread.continued_from,
            continued_changes: thread.continued_changes,
        };
        self.cache_thread(&stored.id, Some(stored.clone()));
        Ok(stored)
    }

    pub(crate) fn mark_history_indexed(&self, thread_id: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT OR IGNORE INTO history_keys (thread_id, key, first_seq) VALUES (?, ?, 0)")?
            .execute(params![thread_id, HISTORY_INDEX_COMPLETE_KEY])?;
        Ok(())
    }

    /// Every worktree we created and have not forgotten: a crash leaves directories
    /// behind that nobody remembers, and this record is the only thing that knows.
    pub fn worktrees(&self) -> Result<Vec<WorktreeRecord>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, project_path, worktree_path, worktree_branch FROM threads
             WHERE worktree_path IS NOT NULL AND ephemeral = 0",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(WorktreeRecord {
                    thread_id: row.get(0)?,
                    repo_path: row.get(1)?,
                    path: row.get(2)?,
                    branch: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// A chat discovered in a provider's own history.
    pub fn add_provider_thread(
        &mut self,
        id: &str,
        provider: ProviderId,
        session: &ProviderHistorySession,
        project_path: Option<&str>,
    ) -> Result<()> {
        self.thread_deletes.finish_now(&self.conn, id)?;
        let mut thread = NewThread::new(
            id,
            project_path.unwrap_or(&session.workspace_path),
            provider,
            if session.title.is_empty() { "Untitled chat" } else { &session.title },
        );
        thread.provider_session_id = Some(session.id.clone());
        thread.created_at = Some(session.created_at as i64);
        self.add_thread(thread)?;
        let closed_at = (session.archived == Some(true)).then_some(session.updated_at as i64);
        let updated_at = session.updated_at as i64;
        self.conn
            .prepare_cached("UPDATE threads SET closed_at = ?, last_active_at = ? WHERE id = ?")?
            .execute(params![closed_at, updated_at, id])?;
        self.update_cached_thread(id, |thread| {
            thread.closed_at = closed_at;
            thread.last_active_at = updated_at;
        });
        self.invalidate_sidebar_threads();
        Ok(())
    }

    /// A chat copied from another app; its transcript is stored here.
    pub fn add_imported_thread(
        &mut self,
        id: &str,
        provider: ProviderId,
        chat: &ImportedChat,
        entries: &[KeyedEvent],
    ) -> Result<()> {
        self.thread_deletes.finish_now(&self.conn, id)?;
        let result = self.tx(|store| {
            if store.has_imported_chat(id)? {
                return Ok(());
            }
            if !store.exists("SELECT 1 FROM threads WHERE id = ?", [id])? {
                let mut thread = NewThread::new(
                    id,
                    chat.project_path.clone(),
                    provider,
                    if chat.title.is_empty() { "Untitled chat" } else { &chat.title },
                );
                thread.provider_session_id = chat.provider_session_id.clone();
                thread.created_at = Some(chat.created_at);
                store.add_thread(thread)?;
            } else {
                // Older builds could commit the header before marking its history index complete.
                store.mark_history_indexed(id)?;
            }
            store.conn.execute(
                "UPDATE threads SET closed_at = ?, last_active_at = ? WHERE id = ?",
                params![chat.archived.then_some(chat.updated_at), chat.updated_at, id],
            )?;
            store.thread_cache.shift_remove(id);
            store.invalidate_sidebar_threads();
            store.write_provider_history(id, &chat.revision, entries)?;
            if chat.provider_session_id.is_none() {
                store.rearm_thread_handover(id)?;
            }
            Ok(())
        });
        if result.is_err() {
            self.thread_cache.shift_remove(id);
            self.invalidate_sidebar_threads();
        }
        result
    }

    /// An intentional restore to an empty transcript is still a completed import.
    pub fn has_imported_chat(&self, id: &str) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM threads WHERE id = ? AND
               (restored_at IS NOT NULL OR EXISTS (SELECT 1 FROM events WHERE thread_id = threads.id))",
            [id],
        )
    }

    pub fn forget_worktree(&mut self, thread_id: &str) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE threads SET worktree_path = NULL, worktree_branch = NULL WHERE id = ?")?
            .execute([thread_id])?;
        self.update_cached_thread(thread_id, |thread| {
            thread.worktree_path = None;
            thread.worktree_branch = None;
        });
        self.update_sidebar_thread(thread_id, |thread| {
            thread.worktree_path = None;
            thread.worktree_branch = None;
        });
        Ok(())
    }

    /// Session-local decisions belong to a durable row.
    pub fn thread_started_this_run(&self, id: &str) -> bool {
        self.started_this_run.contains(id)
    }

    pub fn thread_fallback_titled_this_run(&self, id: &str) -> bool {
        self.fallback_titled_this_run.contains(id)
    }

    pub fn mark_thread_started_this_run(&mut self, id: &str) -> Result<()> {
        if self.thread(id)?.is_some() {
            self.started_this_run.insert(id.to_owned());
        }
        Ok(())
    }

    pub fn mark_thread_fallback_titled_this_run(&mut self, id: &str) -> Result<()> {
        if self.thread(id)?.is_some() {
            self.fallback_titled_this_run.insert(id.to_owned());
        }
        Ok(())
    }

    pub fn thread(&mut self, id: &str) -> Result<Option<StoredThread>> {
        if let Some(cached) = self.thread_cache.get(id) {
            return Ok(cached.clone());
        }
        let thread = self
            .conn
            .prepare_cached("SELECT * FROM threads WHERE id = ?")?
            .query_row([id], to_thread)
            .optional()?
            .flatten();
        self.cache_thread(id, thread.clone());
        Ok(thread)
    }

    /// Newest first: the rail shows recent work at the top.
    pub fn threads(&self, project_path: Option<&str>) -> Result<Vec<StoredThread>> {
        let rows = match project_path {
            Some(path) => self
                .conn
                .prepare_cached("SELECT * FROM threads WHERE project_path = ? AND ephemeral = 0 ORDER BY created_at DESC")?
                .query_map([path], to_thread)?
                .collect::<Result<Vec<_>, _>>()?,
            None => self
                .conn
                .prepare_cached("SELECT * FROM threads WHERE ephemeral = 0 ORDER BY created_at DESC")?
                .query_map([], to_thread)?
                .collect::<Result<Vec<_>, _>>()?,
        };
        Ok(rows.into_iter().flatten().collect())
    }

    /// Compact metadata for the sidebar's all-thread refresh; an immutable snapshot.
    pub fn sidebar_threads(&mut self) -> Result<Arc<Vec<StoredSidebarThread>>> {
        if self.sidebar.threads.is_none() {
            let threads: Vec<StoredSidebarThread> = self
                .conn
                .prepare_cached(
                    "SELECT t.id, t.project_path, t.provider, t.agent, t.connection_id, t.account_id, t.title,
                            t.pinned, t.created_at, t.closed_at,
                            t.worktree_path, t.worktree_branch, t.lifecycle_state, t.lifecycle_at, t.lifecycle_reason, t.wake_at,
                            t.keep_active, t.woke_at, t.unread, t.continued_from, t.last_active_at,
                            s.model AS settings_model
                     FROM threads t LEFT JOIN thread_settings s ON s.thread_id = t.id
                     WHERE t.ephemeral = 0 ORDER BY t.created_at DESC",
                )?
                .query_map([], to_sidebar_thread)?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .collect();
            self.sidebar.indexes =
                Some(threads.iter().enumerate().map(|(index, thread)| (thread.id.clone(), index)).collect::<HashMap<_, _>>());
            self.sidebar.threads = Some(Arc::new(threads));
        }
        self.flush_pending_sidebar_threads();
        Ok(self.sidebar.threads.clone().unwrap_or_default())
    }

    pub fn batch_sidebar_thread_updates<T>(&mut self, operation: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.sidebar.batch_depth += 1;
        let result = operation(self);
        self.sidebar.batch_depth -= 1;
        if self.sidebar.batch_depth == 0 {
            self.flush_pending_sidebar_threads();
        }
        result
    }

    /// One transaction; a failure drops every cached projection it may have touched.
    pub fn batch_lifecycle_updates<T>(&mut self, operation: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.batch_sidebar_thread_updates(|store| {
            let result = store.tx(operation);
            if result.is_err() {
                store.thread_cache.clear();
                store.project_cache.clear();
                store.projects_cache = None;
                store.invalidate_sidebar_threads();
            }
            result
        })
    }

    /// Any rename, the user's own included, settles the title.
    pub fn rename_thread(&mut self, id: &str, title: &str) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE threads SET title = ?, provisional_title = NULL WHERE id = ?")?
            .execute(params![title, id])?;
        self.update_cached_thread(id, |thread| thread.title = title.to_owned());
        self.update_sidebar_thread(id, |thread| thread.title = title.to_owned());
        Ok(())
    }

    /// Mark `title`, taken from the chat's first prompt, as standing in until the provider names it.
    pub fn set_provisional_title(&self, id: &str, title: &str) -> Result<()> {
        self.conn.prepare_cached("UPDATE threads SET provisional_title = ? WHERE id = ?")?.execute(params![title, id])?;
        Ok(())
    }

    /// The stand-in title, while the chat still has it.
    pub fn provisional_title(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .prepare_cached("SELECT provisional_title FROM threads WHERE id = ? AND provisional_title = title")?
            .query_row([id], |row| row.get(0))
            .optional()?)
    }

    pub fn set_thread_pinned(&mut self, id: &str, pinned: bool) -> Result<()> {
        self.conn.prepare_cached("UPDATE threads SET pinned = ? WHERE id = ?")?.execute(params![pinned as i64, id])?;
        self.update_cached_thread(id, |thread| thread.pinned = pinned);
        self.update_sidebar_thread(id, |thread| thread.pinned = pinned);
        Ok(())
    }

    /// Persist the provider's opaque resume identity as thread recovery metadata.
    pub fn set_provider_session_id(&mut self, id: &str, provider_session_id: &str) -> Result<()> {
        if provider_session_id.is_empty() {
            return Err(StoreError::EmptyProviderSessionId);
        }
        let changed = self
            .conn
            .prepare_cached("UPDATE threads SET provider_session_id = ? WHERE id = ?")?
            .execute(params![provider_session_id, id])?;
        if changed == 0 {
            return Err(StoreError::ThreadNotFound);
        }
        self.update_cached_thread(id, |thread| thread.provider_session_id = Some(provider_session_id.to_owned()));
        Ok(())
    }

    // ---- provider history --------------------------------------------------

    fn provider_history_rows(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<ProviderHistoryRecord>> {
        let mut statement = self.conn.prepare_cached(sql)?;
        let rows = statement
            .query_map(params, |row| {
                Ok((
                    row.get::<_, String>("provider")?,
                    row.get::<_, String>("thread_id")?,
                    row.get::<_, String>("metadata")?,
                    row.get::<_, Option<String>>("loaded_revision")?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(provider, thread_id, metadata, loaded_revision)| {
                Some(ProviderHistoryRecord {
                    provider: to_provider_id(&provider)?,
                    thread_id,
                    session: serde_json::from_str(&metadata).ok()?,
                    loaded_revision,
                })
            })
            .collect())
    }

    pub fn provider_histories(&self) -> Result<Vec<ProviderHistoryRecord>> {
        self.provider_history_rows("SELECT * FROM provider_history", [])
    }

    /// The rows that keep one provider's helper sessions out of its chats.
    pub fn internal_provider_histories(&self, provider: ProviderId) -> Result<Vec<ProviderHistoryRecord>> {
        Ok(self
            .provider_history_rows(
                "SELECT * FROM provider_history WHERE provider = ? AND json_extract(metadata, '$.internal') = 1",
                [provider.to_string()],
            )?
            .into_iter()
            .filter(|record| record.session.internal == Some(true))
            .collect())
    }

    /// Imported chats of this provider that now run on a session of their own.
    pub fn moved_provider_threads(&self, provider: ProviderId) -> Result<Vec<StoredThread>> {
        let rows = self
            .conn
            .prepare_cached(
                "SELECT * FROM threads WHERE provider = ? AND id LIKE 'external:%'
                   AND provider_session_id IS NOT NULL",
            )?
            .query_map([provider.to_string()], to_thread)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().flatten().collect())
    }

    /// Include temporary tasks so provider discovery cannot publish their prompts.
    pub fn native_provider_threads(&self, provider: ProviderId) -> Result<Vec<StoredThread>> {
        let rows = self
            .conn
            .prepare_cached(
                "SELECT * FROM threads WHERE provider = ? AND (id NOT LIKE 'external:%'
                   OR id IN (SELECT thread_id FROM left_provider_sessions))",
            )?
            .query_map([provider.to_string()], to_thread)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().flatten().collect())
    }

    /// Whether a client whose cursor is `seq` may still show events a restore removed.
    pub fn history_rewritten_after(&self, thread_id: &str, seq: i64) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM threads WHERE id = ? AND history_rewrite_after < ? AND history_rewrite_through >= ?",
            params![thread_id, seq, seq],
        )
    }

    pub fn provider_history_changed_after(&self, thread_id: &str, seq: i64) -> Result<bool> {
        if self.deleting(thread_id) {
            return Ok(false);
        }
        self.exists(
            "SELECT 1 FROM provider_history_events WHERE thread_id = ? AND event_seq > ? LIMIT 1",
            params![thread_id, seq],
        )
    }

    pub fn save_provider_history(&mut self, provider: ProviderId, thread_id: &str, session: &ProviderHistorySession) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO provider_history (provider, session_id, thread_id, metadata)
                 VALUES (?, ?, ?, ?) ON CONFLICT(provider, session_id) DO UPDATE SET
                   metadata = excluded.metadata,
                   loaded_revision = CASE WHEN provider_history.thread_id = excluded.thread_id
                     THEN provider_history.loaded_revision ELSE NULL END,
                   thread_id = excluded.thread_id",
            )?
            .execute(params![provider.to_string(), session.id, thread_id, serde_json::to_string(session)?])?;
        let updated_at = session.updated_at;
        if let Some(thread) = self.thread(thread_id)?
            && updated_at.is_finite() && updated_at as i64 > thread.last_active_at {
                let at = updated_at as i64;
                self.conn
                    .prepare_cached("UPDATE threads SET last_active_at = ? WHERE id = ?")?
                    .execute(params![at, thread_id])?;
                self.update_cached_thread(thread_id, |thread| thread.last_active_at = at);
                self.update_sidebar_thread(thread_id, |thread| thread.last_active_at = at);
            }
        Ok(())
    }

    /// Saves a provider session as the thread's only history row.
    pub fn replace_provider_history(&mut self, provider: ProviderId, thread_id: &str, session: &ProviderHistorySession) -> Result<()> {
        self.tx(|store| {
            store.conn.execute(
                "DELETE FROM provider_history WHERE thread_id = ? AND NOT (provider = ? AND session_id = ?)",
                params![thread_id, provider.to_string(), session.id],
            )?;
            store.save_provider_history(provider, thread_id, session)
        })
    }

    /// Links a chat to the provider session it goes on in now; a session it ran on
    /// before becomes one it left. `resolve` maps a stored id to the one the
    /// provider lists. Returns the ids of `provider`'s sessions the chat left.
    pub fn link_provider_history(
        &mut self,
        provider: ProviderId,
        thread_id: &str,
        session: &ProviderHistorySession,
        resolve: &dyn Fn(&str) -> String,
    ) -> Result<Vec<String>> {
        self.tx(|store| {
            let provider_name = provider.to_string();
            let earlier: Vec<(String, String)> = store
                .conn
                .prepare_cached(
                    "SELECT provider, session_id FROM provider_history
                     WHERE thread_id = ? AND NOT (provider = ? AND session_id = ?)",
                )?
                .query_map(params![thread_id, provider_name, session.id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let left: Vec<(String, String)> = earlier
                .iter()
                .filter(|(row_provider, session_id)| *row_provider != provider_name || resolve(session_id) != session.id)
                .cloned()
                .collect();
            if !earlier.is_empty() {
                let now = now_ms();
                for (row_provider, session_id) in &left {
                    store.conn.execute(
                        "INSERT INTO left_provider_sessions (provider, session_id, thread_id, left_at)
                         VALUES (?, ?, ?, ?) ON CONFLICT(provider, session_id) DO NOTHING",
                        params![row_provider, session_id, thread_id, now],
                    )?;
                }
                if !left.is_empty() {
                    store
                        .conn
                        .execute("DELETE FROM provider_history_events WHERE thread_id = ? AND active = 1", [thread_id])?;
                }
                store.conn.execute(
                    "DELETE FROM provider_history WHERE thread_id = ? AND NOT (provider = ? AND session_id = ?)",
                    params![thread_id, provider_name, session.id],
                )?;
            }
            store.save_provider_history(provider, thread_id, session)?;
            Ok(left
                .into_iter()
                .filter(|(row_provider, _)| *row_provider == provider_name)
                .map(|(_, session_id)| session_id)
                .collect())
        })
    }

    /// What `provider`'s history source last listed per transcript.
    pub fn provider_history_metadata(&self, provider: ProviderId) -> Result<HashMap<String, ProviderHistoryListing>> {
        let mut statement =
            self.conn.prepare_cached("SELECT locator, revision, session FROM provider_history_metadata WHERE provider = ?")?;
        let rows = statement
            .query_map([provider.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut listings = HashMap::new();
        for (locator, revision, session) in rows {
            // A damaged row only costs one read of its transcript.
            let session = match session {
                None => None,
                Some(raw) => match serde_json::from_str(&raw) {
                    Ok(session) => Some(session),
                    Err(_) => continue,
                },
            };
            listings.insert(locator, ProviderHistoryListing { revision, session });
        }
        Ok(listings)
    }

    /// Records new listings and drops those of transcripts a full listing no longer named.
    pub fn save_provider_history_metadata(
        &mut self,
        provider: ProviderId,
        remembered: &HashMap<String, ProviderHistoryListing>,
        forgotten: &[String],
    ) -> Result<()> {
        self.tx(|store| {
            let provider = provider.to_string();
            for (locator, listing) in remembered {
                let session = listing.session.as_ref().map(serde_json::to_string).transpose()?;
                store
                    .conn
                    .prepare_cached(
                        "INSERT INTO provider_history_metadata (provider, locator, revision, session)
                         VALUES (?, ?, ?, ?) ON CONFLICT (provider, locator) DO UPDATE SET
                           revision = excluded.revision, session = excluded.session",
                    )?
                    .execute(params![provider, locator, listing.revision, session])?;
            }
            for locator in forgotten {
                store
                    .conn
                    .prepare_cached("DELETE FROM provider_history_metadata WHERE provider = ? AND locator = ?")?
                    .execute(params![provider, locator])?;
            }
            Ok(())
        })
    }

    // ---- lifecycle -----------------------------------------------------------

    pub fn settle_thread(&mut self, id: &str, reason: ThreadLifecycleReason, at: i64) -> Result<ThreadLifecycle> {
        let reason_name = match reason {
            ThreadLifecycleReason::Manual => "manual",
            ThreadLifecycleReason::Inactivity => "inactivity",
            ThreadLifecycleReason::ChangeRequest => "change_request",
        };
        let changed = self
            .conn
            .prepare_cached(
                "UPDATE threads SET lifecycle_state = 'settled', lifecycle_at = ?, lifecycle_reason = ?,
                 wake_at = NULL, keep_active = 0, woke_at = NULL WHERE id = ? AND closed_at IS NULL",
            )?
            .execute(params![at, reason_name, id])?;
        if changed == 0 {
            return Err(StoreError::ThreadNotFound);
        }
        let lifecycle = ThreadLifecycle::Settled { reason, settled_at: at };
        self.set_cached_lifecycle(id, &lifecycle);
        Ok(lifecycle)
    }

    fn set_cached_lifecycle(&mut self, id: &str, lifecycle: &ThreadLifecycle) {
        self.update_cached_thread(id, |thread| thread.lifecycle = lifecycle.clone());
        self.update_sidebar_thread(id, |thread| thread.lifecycle = lifecycle.clone());
    }

    pub fn settle_inactive_thread(&mut self, id: &str, cutoff: i64, at: i64) -> Result<Option<ThreadLifecycle>> {
        let changed = self
            .conn
            .prepare_cached(
                "UPDATE threads SET lifecycle_state = 'settled', lifecycle_at = ?,
                 lifecycle_reason = 'inactivity', wake_at = NULL, keep_active = 0, woke_at = NULL
                 WHERE id = ? AND closed_at IS NULL AND lifecycle_state = 'active'
                 AND ephemeral = 0 AND keep_active = 0 AND last_active_at <= ?",
            )?
            .execute(params![at, id, cutoff])?;
        if changed == 0 {
            return Ok(None);
        }
        let lifecycle = ThreadLifecycle::Settled { reason: ThreadLifecycleReason::Inactivity, settled_at: at };
        self.set_cached_lifecycle(id, &lifecycle);
        Ok(Some(lifecycle))
    }

    pub fn snooze_thread(&mut self, id: &str, wake_at: i64, at: i64) -> Result<ThreadLifecycle> {
        let changed = self
            .conn
            .prepare_cached(
                "UPDATE threads SET lifecycle_state = 'snoozed', lifecycle_at = ?,
                 lifecycle_reason = NULL, wake_at = ?, keep_active = 0, woke_at = NULL
                 WHERE id = ? AND closed_at IS NULL",
            )?
            .execute(params![at, wake_at, id])?;
        if changed == 0 {
            return Err(StoreError::ThreadNotFound);
        }
        let lifecycle = ThreadLifecycle::Snoozed { snoozed_at: at, wake_at };
        self.set_cached_lifecycle(id, &lifecycle);
        Ok(lifecycle)
    }

    pub fn activate_thread(&mut self, id: &str, at: i64) -> Result<ThreadLifecycle> {
        let lifecycle = self
            .conn
            .prepare_cached(
                "UPDATE threads SET lifecycle_state = 'active', lifecycle_at = NULL,
                 lifecycle_reason = NULL, wake_at = NULL,
                 woke_at = CASE WHEN lifecycle_state = 'active' THEN woke_at ELSE ? END
                 WHERE id = ? RETURNING woke_at, keep_active",
            )?
            .query_row(params![at, id], to_active_lifecycle)
            .optional()?
            .ok_or(StoreError::ThreadNotFound)?;
        self.set_cached_lifecycle(id, &lifecycle);
        Ok(lifecycle)
    }

    pub fn wake_snoozed_thread(&mut self, id: &str, due_at: i64, at: i64) -> Result<Option<ThreadLifecycle>> {
        let lifecycle = self
            .conn
            .prepare_cached(
                "UPDATE threads SET lifecycle_state = 'active', lifecycle_at = NULL,
                 lifecycle_reason = NULL, wake_at = NULL, woke_at = ?, last_active_at = ?
                 WHERE id = ? AND closed_at IS NULL AND lifecycle_state = 'snoozed'
                   AND ephemeral = 0 AND wake_at <= ? RETURNING woke_at, keep_active",
            )?
            .query_row(params![at, at, id, due_at], to_active_lifecycle)
            .optional()?;
        let Some(lifecycle) = lifecycle else { return Ok(None) };
        self.update_cached_thread(id, |thread| {
            thread.lifecycle = lifecycle.clone();
            thread.last_active_at = at;
        });
        self.update_sidebar_thread(id, |thread| thread.lifecycle = lifecycle.clone());
        Ok(Some(lifecycle))
    }

    /// One write: a failure must not leave the chat woken without the flag.
    pub fn set_thread_keep_active(&mut self, id: &str, keep_active: bool, at: i64) -> Result<ThreadLifecycle> {
        let lifecycle = self
            .conn
            .prepare_cached(
                "UPDATE threads SET lifecycle_state = 'active', lifecycle_at = NULL,
                 lifecycle_reason = NULL, wake_at = NULL,
                 woke_at = CASE WHEN lifecycle_state = 'active' THEN woke_at ELSE ? END, keep_active = ?
                 WHERE id = ? RETURNING woke_at, keep_active",
            )?
            .query_row(params![at, keep_active as i64, id], to_active_lifecycle)
            .optional()?
            .ok_or(StoreError::ThreadNotFound)?;
        self.set_cached_lifecycle(id, &lifecycle);
        Ok(lifecycle)
    }

    /// A closed thread is frozen history: an event landing after close must not
    /// resurrect it, nor fail the dispatch that already appended the event.
    pub fn touch_thread(&mut self, id: &str, unread: bool, at: i64) -> Result<ThreadLifecycle> {
        let retained = self.thread(id)?.ok_or(StoreError::ThreadNotFound)?;
        if retained.closed_at.is_some() {
            return Ok(retained.lifecycle);
        }
        let lifecycle = if matches!(retained.lifecycle, ThreadLifecycle::Active { .. }) {
            let changed = self
                .conn
                .prepare_cached("UPDATE threads SET last_active_at = ?, unread = MAX(unread, ?) WHERE id = ? AND closed_at IS NULL")?
                .execute(params![at, unread as i64, id])?;
            if changed == 0 {
                return Err(StoreError::ThreadNotFound);
            }
            retained.lifecycle
        } else {
            self.conn
                .prepare_cached(
                    "UPDATE threads SET lifecycle_state = 'active', lifecycle_at = NULL,
                     lifecycle_reason = NULL, wake_at = NULL,
                     woke_at = CASE WHEN lifecycle_state = 'active' THEN woke_at ELSE ? END,
                     last_active_at = ?, unread = MAX(unread, ?)
                     WHERE id = ? AND closed_at IS NULL RETURNING woke_at, keep_active",
                )?
                .query_row(params![at, at, unread as i64, id], to_active_lifecycle)
                .optional()?
                .ok_or(StoreError::ThreadNotFound)?
        };
        self.update_cached_thread(id, |thread| {
            thread.lifecycle = lifecycle.clone();
            thread.unread = thread.unread || unread;
            thread.last_active_at = at;
        });
        self.update_sidebar_thread(id, |thread| {
            thread.lifecycle = lifecycle.clone();
            thread.unread = thread.unread || unread;
            thread.last_active_at = at;
        });
        Ok(lifecycle)
    }

    pub fn mark_thread_read(&mut self, id: &str) -> Result<()> {
        let changed = self
            .conn
            .prepare_cached("UPDATE threads SET unread = 0, woke_at = NULL WHERE id = ? AND closed_at IS NULL")?
            .execute([id])?;
        if changed == 0 {
            // Closed history is read-only; a missing id is still a caller error.
            if self.thread(id)?.is_none() {
                return Err(StoreError::ThreadNotFound);
            }
            return Ok(());
        }
        let clear = |lifecycle: &mut ThreadLifecycle| {
            if let ThreadLifecycle::Active { woke_at, .. } = lifecycle {
                *woke_at = None;
            }
        };
        self.update_cached_thread(id, |thread| {
            clear(&mut thread.lifecycle);
            thread.unread = false;
        });
        self.update_sidebar_thread(id, |thread| {
            clear(&mut thread.lifecycle);
            thread.unread = false;
        });
        Ok(())
    }

    pub fn due_snoozed_thread_ids(&self, now: i64) -> Result<Vec<String>> {
        self.strings(
            "SELECT id FROM threads WHERE closed_at IS NULL AND lifecycle_state = 'snoozed'
             AND ephemeral = 0 AND wake_at <= ? ORDER BY wake_at",
            [now],
        )
    }

    /// `(id, unread)` of active threads idle since `cutoff`, oldest first.
    pub fn inactive_thread_candidates(&self, cutoff: i64) -> Result<Vec<(String, bool)>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, unread FROM threads
             WHERE closed_at IS NULL AND lifecycle_state = 'active'
               AND ephemeral = 0 AND keep_active = 0 AND last_active_at <= ?
             ORDER BY last_active_at",
        )?;
        let rows = statement
            .query_map([cutoff], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? == 1)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The next time a lifecycle refresh can change persisted state.
    pub fn next_lifecycle_refresh_at(&mut self) -> Result<Option<i64>> {
        let snoozed: Option<i64> = self
            .conn
            .prepare_cached(
                "SELECT MIN(wake_at) FROM threads
                 WHERE closed_at IS NULL AND lifecycle_state = 'snoozed' AND ephemeral = 0",
            )?
            .query_row([], |row| row.get(0))?;
        let settle_at = match self.sidebar_settings()?.auto_settle_days {
            None => None,
            Some(days) => {
                let oldest: Option<i64> = self
                    .conn
                    .prepare_cached(
                        "SELECT MIN(last_active_at) FROM threads
                         WHERE closed_at IS NULL AND lifecycle_state = 'active'
                           AND ephemeral = 0 AND keep_active = 0",
                    )?
                    .query_row([], |row| row.get(0))?;
                oldest.map(|oldest| oldest + days.get() as i64 * 24 * 60 * 60 * 1_000)
            }
        };
        Ok(match (snoozed, settle_at) {
            (Some(snoozed), Some(settle)) => Some(snoozed.min(settle)),
            (snoozed, settle) => snoozed.or(settle),
        })
    }

    // ---- close, move, delete --------------------------------------------------

    /// The sub-agent chats a chat started, oldest first.
    pub fn owned_thread_ids(&self, owner_thread_id: &str) -> Result<Vec<String>> {
        self.strings("SELECT id FROM threads WHERE owner_thread_id = ? ORDER BY created_at", [owner_thread_id])
    }

    /// Marks a session finished without discarding it.
    pub fn close_thread(&mut self, id: &str) -> Result<()> {
        let closed_at = now_ms();
        self.tx(|store| {
            store.clear_queued_turns_inner(id)?;
            store.conn.execute("UPDATE threads SET closed_at = ? WHERE id = ?", params![closed_at, id])?;
            store.delete_saved_replay(id)?;
            Ok(())
        })?;
        self.forget_replay(id);
        self.update_cached_thread(id, |thread| thread.closed_at = Some(closed_at));
        self.update_sidebar_thread(id, |thread| thread.closed_at = Some(closed_at));
        Ok(())
    }

    /// Clears the closed mark of an imported chat its provider can resume again.
    pub fn reopen_thread(&mut self, id: &str) -> Result<()> {
        self.conn.prepare_cached("UPDATE threads SET closed_at = NULL WHERE id = ?")?.execute([id])?;
        self.update_cached_thread(id, |thread| thread.closed_at = None);
        self.update_sidebar_thread(id, |thread| thread.closed_at = None);
        Ok(())
    }

    /// Keeps a deleted chat's saved session out of history imports.
    fn leave_provider_session(&self, thread: &StoredThread) -> Result<()> {
        let session = thread.provider_session_id.as_deref().unwrap_or(&thread.id);
        let provider = thread.provider.to_string();
        self.conn
            .prepare_cached(
                "INSERT INTO left_provider_sessions (provider, session_id, thread_id, left_at)
                 SELECT ?, ?, ?, ? WHERE NOT EXISTS (
                   SELECT 1 FROM threads
                   WHERE provider = ? AND id <> ? AND COALESCE(provider_session_id, id) = ?)
                 ON CONFLICT(provider, session_id) DO NOTHING",
            )?
            .execute(params![provider, session, thread.id, now_ms(), provider, thread.id, session])?;
        Ok(())
    }

    pub(crate) fn delete_search_rows(&self, ids: &[String]) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM session_search WHERE thread_id IN (SELECT value FROM json_each(?))")?
            .execute([serde_json::to_string(ids)?])?;
        Ok(())
    }

    fn forget_deleted_threads(&mut self, ids: &[String]) {
        self.search_revision += 1;
        for thread_id in ids {
            self.history_delta_runs.remove(thread_id);
            self.ephemeral_threads.remove(thread_id);
            self.forget_replay(thread_id);
            self.cache_thread(thread_id, None);
        }
        if self.queued_thread_ids_cache.as_ref().is_some_and(|cached| ids.iter().any(|id| cached.contains(id))) {
            self.queued_thread_ids_cache = None;
        }
        self.invalidate_sidebar_threads();
    }

    /// Deletes a chat and its sub-agent chats in one transaction. `keep_session_out`:
    /// the user deleted the chat; provider history must never import it again.
    pub fn delete_thread(&mut self, id: &str, keep_session_out: bool) -> Result<()> {
        let thread = self.thread(id)?;
        if thread.as_ref().is_some_and(|thread| thread.worktree_path.is_some()) {
            return Err(StoreError::CheckoutNotDiscarded);
        }
        let mut ids = vec![id.to_owned()];
        ids.extend(self.owned_thread_ids(id)?);
        self.tx(|store| {
            if let Some(thread) = thread.as_ref().filter(|thread| keep_session_out && !thread.ephemeral) {
                store.leave_provider_session(thread)?;
            }
            store.delete_search_rows(&ids)?;
            for thread_id in &ids {
                for table in
                    ["events", "checkpoints", "restore_undos", "diff_decisions", "design_runs", "history_keys", "history_state_events"]
                {
                    store.conn.prepare_cached(&format!("DELETE FROM {table} WHERE thread_id = ?"))?.execute([thread_id])?;
                }
                subagent_runs::delete_for(&store.conn, thread_id)?;
                store.conn.prepare_cached("DELETE FROM threads WHERE id = ?")?.execute([thread_id])?;
            }
            Ok(())
        })?;
        self.forget_deleted_threads(&ids);
        Ok(())
    }

    /// Deletes a chat as `delete_thread` does, without holding the writer for the
    /// seconds a long chat takes: one short transaction removes the chats' own rows;
    /// their events and derived rows go in bounded batches (`finish_thread_deletes`).
    pub fn begin_thread_delete(&mut self, id: &str, keep_session_out: bool) -> Result<()> {
        if !self.thread_deletes.available {
            return self.delete_thread(id, keep_session_out);
        }
        let thread = self.thread(id)?;
        if thread.as_ref().is_some_and(|thread| thread.worktree_path.is_some()) {
            return Err(StoreError::CheckoutNotDiscarded);
        }
        let mut ids = vec![id.to_owned()];
        ids.extend(self.owned_thread_ids(id)?);
        // Without foreign keys the chat's row does not cascade into every row naming it.
        self.conn.execute_batch("PRAGMA foreign_keys = OFF")?;
        let result = self.tx(|store| {
            if let Some(thread) = thread.as_ref().filter(|thread| keep_session_out && !thread.ephemeral) {
                store.leave_provider_session(thread)?;
            }
            store.thread_deletes.mark(&store.conn, &ids, now_ms())?;
            for thread_id in &ids {
                for table in THREAD_ROW_TABLES {
                    store.conn.prepare_cached(&format!("DELETE FROM {table} WHERE thread_id = ?"))?.execute([thread_id])?;
                }
                subagent_runs::delete_for(&store.conn, thread_id)?;
                store.conn.prepare_cached("DELETE FROM threads WHERE id = ?")?.execute([thread_id])?;
            }
            Ok(())
        });
        self.conn.execute_batch("PRAGMA foreign_keys = ON")?;
        result?;
        self.thread_deletes.enqueue(&ids);
        self.forget_deleted_threads(&ids);
        Ok(())
    }

    /// Whether deleted chats still have rows to remove.
    pub fn has_thread_delete_work(&self) -> bool {
        self.thread_deletes.has_work()
    }

    /// One bounded transaction of delete work; whether work is left. The async
    /// handle runs these one per writer turn so other requests go in between.
    pub fn run_thread_delete_turn(&mut self) -> Result<bool> {
        if self.closed {
            return Err(StoreError::ClosedDuringDelete);
        }
        self.thread_deletes.run_turn(&self.conn, THREAD_DELETE_TURN_BUDGET)
    }

    /// Runs every delete turn now (maintenance and tests).
    pub fn finish_thread_deletes(&mut self) -> Result<()> {
        while self.run_thread_delete_turn()? {}
        Ok(())
    }

    /// Moves a chat to another provider's session. The conversation so far goes
    /// with the first prompt that session accepts (`thread_needs_handover`).
    pub fn move_thread_to_provider(&mut self, thread_id: &str, next: &ProviderMove) -> Result<()> {
        let current = self.thread(thread_id)?.ok_or(StoreError::ThreadNotFound)?;
        self.tx(|store| {
            let left = current.provider_session_id.as_deref().unwrap_or(&current.id);
            if left != next.provider_session_id || current.provider != next.provider {
                store.conn.execute(
                    "INSERT INTO left_provider_sessions (provider, session_id, thread_id, left_at)
                     VALUES (?, ?, ?, ?) ON CONFLICT(provider, session_id) DO NOTHING",
                    params![current.provider.to_string(), left, thread_id, now_ms()],
                )?;
            }
            store.conn.execute(
                "UPDATE threads SET provider = ?, agent = ?, connection_id = NULL, account_id = ?,
                   provider_session_id = ?, handover_pending = ?, continue_context_pending = 0,
                   restore_context_pending = 0
                 WHERE id = ?",
                params![
                    next.provider.to_string(),
                    next.agent,
                    next.account_id,
                    next.provider_session_id,
                    (!next.carried) as i64,
                    thread_id
                ],
            )?;
            store.conn.execute("DELETE FROM thread_runtime_state WHERE thread_id = ?", [thread_id])?;
            store.conn.execute("DELETE FROM provider_history WHERE thread_id = ?", [thread_id])?;
            if !next.carried {
                store.conn.execute("DELETE FROM provider_history_events WHERE thread_id = ? AND active = 1", [thread_id])?;
            }
            Ok(())
        })?;
        self.update_cached_thread(thread_id, |thread| {
            thread.provider = next.provider;
            thread.agent = next.agent.clone();
            thread.connection_id = None;
            thread.account_id = next.account_id.clone();
            thread.provider_session_id = Some(next.provider_session_id.clone());
        });
        self.update_sidebar_thread(thread_id, |thread| {
            thread.provider = next.provider;
            thread.agent = next.agent.clone();
            thread.connection_id = None;
            thread.account_id = next.account_id.clone();
        });
        Ok(())
    }

    fn flag(&self, sql: &str, thread_id: &str) -> Result<bool> {
        self.exists(sql, [thread_id])
    }

    fn set_flag(&self, sql: &str, thread_id: &str) -> Result<()> {
        self.conn.prepare_cached(sql)?.execute([thread_id])?;
        Ok(())
    }

    pub fn thread_needs_restore_context(&self, thread_id: &str) -> Result<bool> {
        self.flag("SELECT 1 FROM threads WHERE id = ? AND restore_context_pending = 1", thread_id)
    }

    pub fn clear_thread_restore_context(&self, thread_id: &str) -> Result<()> {
        self.set_flag("UPDATE threads SET restore_context_pending = 0 WHERE id = ?", thread_id)
    }

    /// A chat that continues an earlier one has not yet sent that conversation.
    pub fn thread_needs_continue_context(&self, thread_id: &str) -> Result<bool> {
        self.flag("SELECT 1 FROM threads WHERE id = ? AND continue_context_pending = 1", thread_id)
    }

    pub fn clear_thread_continue_context(&self, thread_id: &str) -> Result<()> {
        self.set_flag("UPDATE threads SET continue_context_pending = 0 WHERE id = ?", thread_id)
    }

    /// The chat moved to another provider and its conversation has not gone there yet.
    pub fn thread_needs_handover(&self, thread_id: &str) -> Result<bool> {
        self.flag("SELECT 1 FROM threads WHERE id = ? AND handover_pending = 1", thread_id)
    }

    pub fn clear_thread_handover(&self, thread_id: &str) -> Result<()> {
        self.set_flag("UPDATE threads SET handover_pending = 0 WHERE id = ?", thread_id)
    }

    /// The handover did not reach the new session after all.
    pub fn rearm_thread_handover(&self, thread_id: &str) -> Result<()> {
        self.set_flag("UPDATE threads SET handover_pending = 1 WHERE id = ?", thread_id)
    }

    /// Sessions of this provider that chats ran on before they moved elsewhere.
    pub fn left_provider_sessions(&self, provider: ProviderId) -> Result<Vec<String>> {
        self.strings("SELECT session_id FROM left_provider_sessions WHERE provider = ?", [provider.to_string()])
    }
}
