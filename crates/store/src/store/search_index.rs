//! Cross-session search over the `session_search` FTS5 table.


use egoista_contracts::{SessionSearchResult, SessionSearchResultResultId};
use rusqlite::params;

use super::events::SearchableEntry;
use super::{SearchSnapshot, Store, StoreError, now_ms, to_provider_id};
use crate::error::Result;
use crate::search::{
    SearchCursor, ascii_fts_text_tokens, ascii_fts_tokens_definitely_miss, comparable_search_token,
    create_search_snippet_with_comparable_terms, decode_cursor, encode_cursor, encode_search_result_ids, search_terms,
    to_fts_query,
};
use crate::store::types::{SessionSearchOptions, SessionSearchPage};

const SEARCH_SNAPSHOT_TTL_MS: i64 = 5 * 60 * 1_000;
/// The renderer owns one active search; keep a few recent cursors for backtracking.
const MAX_SEARCH_SNAPSHOTS: usize = 8;
const MAX_SEARCH_PAGE_SIZE: i64 = 100;
/// The most ranked rows one read takes while it skips rows search no longer shows.
const MAX_SEARCH_SKIP_PAGE_SIZE: usize = 2_000;

struct SearchRow {
    project_path: String,
    project_name: String,
    thread_id: String,
    thread_title: String,
    provider: String,
    event_seq: i64,
    turn_id: String,
    created_at: i64,
    position: i64,
    text: String,
}

impl Store {
    pub(crate) fn index_search_entry(&mut self, seq: i64, thread_id: &str, at: i64, entry: &SearchableEntry) -> Result<()> {
        let previous_revision = self.search_revision;
        let created_at = if entry.created_at.is_finite() { entry.created_at as i64 } else { at };
        self.conn
            .prepare_cached(
                "INSERT INTO session_search (rowid, thread_id, event_seq, turn_id, created_at, text)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )?
            .execute(params![seq, thread_id, seq, entry.turn_id, created_at, entry.text])?;
        self.search_revision = previous_revision + 1;
        if self.search_snapshots.is_empty() {
            return Ok(());
        }
        // A retained ranking stays valid while the new row certainly cannot match it.
        let thread = self.thread_cache.get(thread_id).cloned().flatten();
        let mut tokens: Option<Option<Vec<String>>> = None;
        let revision = self.search_revision;
        for snapshot in self.search_snapshots.values_mut() {
            if snapshot.revision != previous_revision {
                continue;
            }
            if let Some(thread) = &thread {
                let other_project = snapshot.project_path.as_ref().is_some_and(|path| *path != thread.project_path);
                let other_provider = snapshot.provider.is_some_and(|provider| provider != thread.provider);
                if other_project || other_provider {
                    snapshot.revision = revision;
                    continue;
                }
            }
            let tokens = tokens.get_or_insert_with(|| ascii_fts_text_tokens(&entry.text));
            let Some(tokens) = tokens else { continue };
            if ascii_fts_tokens_definitely_miss(&snapshot.terms, tokens) {
                snapshot.revision = revision;
            }
        }
        Ok(())
    }

    fn prune_search_snapshots(&mut self, now: i64, reserve_slot: bool) {
        self.search_snapshots.retain(|_, snapshot| snapshot.expires_at > now);
        let retained = MAX_SEARCH_SNAPSHOTS - usize::from(reserve_slot);
        while self.search_snapshots.len() > retained {
            self.search_snapshots.shift_remove_index(0);
        }
    }

    /// One page of ranked results. Cursors bind to the query and filters they
    /// were issued for and keep the original ranking for five minutes.
    pub fn search_sessions(&mut self, options: &SessionSearchOptions) -> Result<SessionSearchPage> {
        let limit = options.limit.unwrap_or(25).clamp(1, MAX_SEARCH_PAGE_SIZE) as usize;
        let terms = search_terms(&options.query);
        if terms.is_empty() {
            return Ok(SessionSearchPage { results: Vec::new(), next_cursor: None });
        }
        let fts_query = to_fts_query(&terms);
        let cursor = decode_cursor(options.cursor.as_deref());
        let provider_name = options.provider.map(|provider| provider.to_string());
        let now = now_ms();
        self.prune_search_snapshots(now, false);

        let (snapshot_id, snapshot) = if let Some(cursor) = &cursor {
            let Some(mut retained) = self.search_snapshots.shift_remove(&cursor.snapshot_id) else {
                return Err(StoreError::SearchExpired);
            };
            if retained.expires_at <= now {
                return Err(StoreError::SearchExpired);
            }
            if retained.fts_query != fts_query
                || retained.project_path != options.project_path
                || retained.provider != options.provider
            {
                self.search_snapshots.insert(cursor.snapshot_id.clone(), retained);
                return Err(StoreError::SearchCursorMismatch);
            }
            retained.expires_at = now + SEARCH_SNAPSHOT_TTL_MS;
            self.search_snapshots.insert(cursor.snapshot_id.clone(), retained.clone());
            (cursor.snapshot_id.clone(), retained)
        } else {
            let cached = self.search_snapshots.iter().find_map(|(id, retained)| {
                (retained.revision == self.search_revision
                    && retained.fts_query == fts_query
                    && retained.project_path == options.project_path
                    && retained.provider == options.provider)
                    .then(|| id.clone())
            });
            if let Some(id) = cached {
                let mut snapshot = self.search_snapshots.shift_remove(&id).expect("found above");
                snapshot.expires_at = now + SEARCH_SNAPSHOT_TTL_MS;
                self.search_snapshots.insert(id.clone(), snapshot.clone());
                (id, snapshot)
            } else {
                self.prune_search_snapshots(now, true);
                let row_ids = self.ranked_search_row_ids(&fts_query, options.project_path.as_deref(), provider_name.as_deref())?;
                let id = uuid::Uuid::new_v4().to_string();
                let snapshot = SearchSnapshot {
                    fts_query: fts_query.clone(),
                    terms: terms.clone(),
                    project_path: options.project_path.clone(),
                    provider: options.provider,
                    revision: self.search_revision,
                    expires_at: now + SEARCH_SNAPSHOT_TTL_MS,
                    row_ids: row_ids.into(),
                };
                self.search_snapshots.insert(id.clone(), snapshot.clone());
                (id, snapshot)
            }
        };

        let mut position = cursor.as_ref().map_or(0, |cursor| cursor.position as usize);
        let mut rows: Vec<SearchRow> = Vec::new();
        let mut page_size = limit + 1;
        // A retained ranking may outlive a project, thread, or indexed event.
        while rows.len() <= limit && position < snapshot.row_ids.len() {
            let end = (position + page_size).min(snapshot.row_ids.len());
            let page = &snapshot.row_ids[position..end];
            let visible = self.read_search_rows(position, page)?;
            let shown = visible.len();
            rows.extend(visible);
            position = end;
            // An older store's tool output can fill long runs of the ranking.
            if shown < page.len() {
                page_size = (page_size * 4).min(MAX_SEARCH_SKIP_PAGE_SIZE);
            }
        }
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        let comparable: Vec<String> = terms.iter().map(|term| comparable_search_token(term)).collect();
        let ids = encode_search_result_ids(&self.search_result_key, &rows.iter().map(|row| row.event_seq).collect::<Vec<_>>());
        let next_cursor = match rows.last() {
            Some(last) if has_more => Some(encode_cursor(&SearchCursor { snapshot_id, position: last.position })),
            _ => None,
        };
        let results = rows
            .into_iter()
            .zip(ids)
            .filter_map(|(row, id)| {
                Some(SessionSearchResult {
                    created_at: row.created_at as f64,
                    project_name: row.project_name,
                    project_path: row.project_path,
                    provider: to_provider_id(&row.provider)?,
                    result_id: SessionSearchResultResultId::try_from(id).ok(),
                    snippet: create_search_snippet_with_comparable_terms(&row.text, &comparable),
                    thread_id: row.thread_id,
                    thread_title: row.thread_title,
                    turn_id: row.turn_id,
                })
            })
            .collect();
        Ok(SessionSearchPage { results, next_cursor })
    }

    fn ranked_search_row_ids(&self, fts_query: &str, project_path: Option<&str>, provider: Option<&str>) -> Result<Vec<i64>> {
        let mut clauses = vec!["session_search MATCH ?".to_owned()];
        let mut values: Vec<rusqlite::types::Value> = vec![fts_query.to_owned().into()];
        // A deleted chat keeps its search rows until the batches reach them.
        if !self.thread_deletes.pending().is_empty() {
            clauses.push("session_search.thread_id NOT IN (SELECT thread_id FROM thread_deletions)".into());
        }
        let mut thread_filters = Vec::new();
        if let Some(path) = project_path {
            thread_filters.push("threads.project_path = ?");
            values.push(path.to_owned().into());
        }
        if let Some(provider) = provider {
            thread_filters.push("threads.provider = ?");
            values.push(provider.to_owned().into());
        }
        if !thread_filters.is_empty() {
            clauses.push(format!(
                "session_search.thread_id IN (SELECT threads.id FROM threads WHERE {})",
                thread_filters.join(" AND ")
            ));
        }
        let sql = format!(
            "SELECT session_search.rowid AS search_rowid
             FROM session_search
             WHERE {}
             ORDER BY rank, session_search.created_at DESC, session_search.rowid DESC",
            clauses.join(" AND ")
        );
        let mut statement = self.conn.prepare_cached(&sql)?;
        let ids = statement.query_map(rusqlite::params_from_iter(values), |row| row.get(0))?.collect::<Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    fn read_search_rows(&self, offset: usize, row_ids: &[i64]) -> Result<Vec<SearchRow>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT projects.path AS project_path, projects.name AS project_name,
                    threads.id AS thread_id, threads.title AS thread_title,
                    threads.provider, session_search.event_seq, session_search.turn_id,
                    session_search.created_at,
                    CAST(page.key AS INTEGER) + ? + 1 AS position,
                    session_search.text
             FROM json_each(?) AS page
             JOIN session_search ON session_search.rowid = CAST(page.value AS INTEGER)
             JOIN threads ON threads.id = session_search.thread_id
             JOIN projects ON projects.path = threads.project_path
             LEFT JOIN events ON events.seq = session_search.event_seq
             -- Stores written before tool and error text left the index still hold it.
             WHERE COALESCE(
                     json_extract(
                       CASE WHEN json_valid(events.payload) THEN events.payload END,
                       '$.item.type'
                     ),
                     ''
                   ) NOT IN ('tool_call', 'error')
             ORDER BY CAST(page.key AS INTEGER)",
        )?;
        let rows = statement
            .query_map(params![offset as i64, serde_json::to_string(row_ids)?], |row| {
                Ok(SearchRow {
                    project_path: row.get(0)?,
                    project_name: row.get(1)?,
                    thread_id: row.get(2)?,
                    thread_title: row.get(3)?,
                    provider: row.get(4)?,
                    event_seq: super::int_column(row, "event_seq")?.unwrap_or(0),
                    turn_id: row.get(6)?,
                    created_at: super::int_column(row, "created_at")?.unwrap_or(0),
                    position: row.get(8)?,
                    text: row.get(9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().filter(|row| to_provider_id(&row.provider).is_some()).collect())
    }
}
