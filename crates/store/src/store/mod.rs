//! Port of `store.ts`: everything that has to survive a restart.
//!
//! A thread is stored as its event log rather than as a rendered result. The
//! derived tables (search, usage, inbox, user submissions, turn diffs, recovery
//! lifecycles and the history index) are written in the same transaction as the
//! event that feeds them, and rebuilt from the log when a build that changed
//! one of them opens the database for the first time.
//!
//! `Store` is synchronous and owns one SQLite connection; it is `Send` but not
//! `Sync`. [`crate::StoreHandle`] runs it on a dedicated writer thread for async
//! callers and batches streamed appends into shared transactions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use egoista_contracts::{
    DomainEvent, ProviderId, SidebarSettings, ThreadLifecycle, ThreadLifecycleReason,
};
use indexmap::{IndexMap, IndexSet};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};

use crate::data_lease::canonical_data_path;
use crate::error::{Result, StoreError};
use crate::history::HistoryEntry;
use crate::schema::{self, settings};
use crate::thread_deletes::ThreadDeletes;

pub(crate) mod checkpoints;
pub(crate) mod events;
pub(crate) mod queue;
pub(crate) mod replay_cache;
pub(crate) mod search_index;
pub(crate) mod settings_store;
pub(crate) mod threads;
pub mod types;

pub use types::*;

/// Keep hot thread metadata without retaining every thread in a large workspace.
const THREAD_CACHE_LIMIT: usize = 128;
/// Rows of the retired queue mutation log removed per start.
const QUEUED_TURN_LOG_DRAIN_BATCH: i64 = 10_000;
/// Streams that interleave name a few items at a time. Forgetting one only
/// writes its keys again.
const HISTORY_DELTA_RUNS_PER_THREAD: usize = 8;
/// A `history_keys` row with this key marks a thread whose index covers every row.
pub(crate) const HISTORY_INDEX_COMPLETE_KEY: &str = "";

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// The restart notice the store appends to a turn its last run left open.
pub fn restart_interruption_message() -> String {
    format!("Turn interrupted: {} restarted. Send a new message to continue.", crate::PRODUCT_NAME)
}

/// Read one stored event without letting a row this build cannot interpret deny
/// the rest of the log: the row becomes a tombstone, skipped by every reader.
pub(crate) fn parse_domain_event(payload: &str, context: &dyn std::fmt::Display) -> Option<DomainEvent> {
    match serde_json::from_str::<DomainEvent>(payload) {
        Ok(event) => Some(event),
        Err(_) => {
            let kind = serde_json::from_str::<serde_json::Value>(payload)
                .ok()
                .and_then(|value| value.get("type").and_then(|kind| kind.as_str()).map(str::to_owned));
            match kind {
                Some(kind) => tracing::warn!("[store] {context}: skipped a stored event this build cannot read (type '{kind}')"),
                None => tracing::warn!("[store] {context}: skipped a stored event this build cannot read"),
            }
            None
        }
    }
}

static WARNED_UNKNOWN_PROVIDERS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// A provider this build does not ship stays stored; readers skip its rows.
pub(crate) fn to_provider_id(provider: &str) -> Option<ProviderId> {
    if let Ok(id) = provider.parse::<ProviderId>() {
        return Some(id);
    }
    let mut warned = WARNED_UNKNOWN_PROVIDERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if warned.insert(provider.to_owned()) {
        tracing::warn!("[store] skipped a thread row with unknown provider '{provider}'");
    }
    None
}

/// An integer column, tolerating a REAL that holds an integer.
pub(crate) fn int_column(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<i64>> {
    let value = match row.get::<_, Value>(name) {
        Err(rusqlite::Error::InvalidColumnName(_)) => return Ok(None),
        other => other?,
    };
    Ok(match value {
        Value::Integer(value) => Some(value),
        Value::Real(value) if value.fract() == 0.0 => Some(value as i64),
        _ => None,
    })
}

/// Corrupt stored timestamps normalize to 0 rather than fail the whole row.
fn stored_timestamp(value: Option<i64>) -> i64 {
    value.filter(|value| *value >= 0).unwrap_or(0)
}

pub(crate) fn active_lifecycle(keep_active: bool, woke_at: Option<i64>) -> ThreadLifecycle {
    ThreadLifecycle::Active { keep_active, woke_at }
}

pub(crate) fn to_active_lifecycle(row: &Row<'_>) -> rusqlite::Result<ThreadLifecycle> {
    let woke_at = int_column(row, "woke_at")?.filter(|value| *value >= 0);
    Ok(active_lifecycle(int_column(row, "keep_active")? == Some(1), woke_at))
}

pub(crate) fn to_thread_lifecycle(row: &Row<'_>) -> rusqlite::Result<ThreadLifecycle> {
    let state: String = match row.get("lifecycle_state") {
        Err(rusqlite::Error::InvalidColumnName(_)) => "active".into(),
        other => other?,
    };
    let created_at = int_column(row, "created_at")?;
    let lifecycle_at = int_column(row, "lifecycle_at")?.or(created_at);
    match state.as_str() {
        "settled" => {
            let reason: Option<String> = row.get("lifecycle_reason").ok().flatten();
            let reason = match reason.as_deref() {
                Some("inactivity") => ThreadLifecycleReason::Inactivity,
                Some("change_request") => ThreadLifecycleReason::ChangeRequest,
                _ => ThreadLifecycleReason::Manual,
            };
            Ok(ThreadLifecycle::Settled { reason, settled_at: stored_timestamp(lifecycle_at) })
        }
        "snoozed" => Ok(ThreadLifecycle::Snoozed {
            snoozed_at: stored_timestamp(lifecycle_at),
            wake_at: stored_timestamp(int_column(row, "wake_at")?.or(created_at)),
        }),
        "active" => to_active_lifecycle(row),
        other => {
            // A state only a newer build understands: report the thread as plainly active.
            tracing::warn!("[store] unknown lifecycle state '{other}', treating as active");
            Ok(active_lifecycle(int_column(row, "keep_active")? == Some(1), None))
        }
    }
}

#[derive(Debug, Default)]
struct SidebarCache {
    threads: Option<Arc<Vec<StoredSidebarThread>>>,
    indexes: Option<HashMap<String, usize>>,
    pending: Option<Vec<StoredSidebarThread>>,
    batch_depth: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct CachedReplay {
    pub seq: i64,
    pub entries: Arc<Vec<HistoryEntry>>,
    pub bytes: usize,
    pub tail: bool,
    /// Set on a replay over the byte budget: when it was last read.
    pub used_at: Option<Instant>,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchSnapshot {
    pub fts_query: String,
    pub terms: Vec<String>,
    pub project_path: Option<String>,
    pub provider: Option<ProviderId>,
    pub revision: u64,
    pub expires_at: i64,
    pub row_ids: Arc<[i64]>,
}

pub struct Store {
    conn: Connection,
    location: PathBuf,
    checkpoint_namespace: String,
    search_result_key: [u8; 32],
    thread_deletes: ThreadDeletes,
    closed: bool,
    projects_cache: Option<Arc<Vec<StoredProject>>>,
    project_cache: HashMap<String, StoredProject>,
    queued_thread_ids_cache: Option<Arc<HashSet<String>>>,
    /// `None` is a retained miss.
    thread_cache: IndexMap<String, Option<StoredThread>>,
    started_this_run: HashSet<String>,
    fallback_titled_this_run: HashSet<String>,
    sidebar: SidebarCache,
    sidebar_settings_cache: Option<SidebarSettings>,
    /// Compact replays by thread. `tail` is false once an event lands after it.
    replay_cache: IndexMap<String, CachedReplay>,
    replay_cache_bytes: usize,
    oversized_release_at: Option<Instant>,
    /// Replays still to be written, oldest first.
    unsaved_replays: IndexMap<String, (i64, Arc<str>)>,
    unsaved_replay_bytes: usize,
    replay_write_at: Option<Instant>,
    /// Search cursors are process-local; retained packed row ids.
    search_snapshots: IndexMap<String, SearchSnapshot>,
    /// Fresh searches may share ranked ids only while the searchable index is unchanged.
    search_revision: u64,
    /// Keeps the streamed-event path from querying SQLite just to skip search indexing.
    ephemeral_threads: HashSet<String>,
    /// Each thread's recently indexed delta runs (turn and item pairs), oldest first.
    history_delta_runs: HashMap<String, IndexSet<(String, String)>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("location", &self.location).finish_non_exhaustive()
    }
}

/// Which derived indexes an open rebuilds from the event log.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DerivedIndexRebuild {
    pub search: bool,
    pub usage: bool,
    pub inbox: bool,
    pub user_submission: bool,
    pub turn_diff: bool,
    pub recovery: bool,
}

impl DerivedIndexRebuild {
    fn any(&self) -> bool {
        self.search || self.usage || self.inbox || self.user_submission || self.turn_diff || self.recovery
    }
}

impl Store {
    /// An in-memory store, for tests.
    pub fn open_in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    /// Open (or create) the database at `location`; `:memory:` for tests.
    pub fn open(location: impl AsRef<Path>) -> Result<Self> {
        let location = location.as_ref();
        let memory = location.as_os_str() == ":memory:";
        let location = if memory { location.to_path_buf() } else { canonical_data_path(location)? };
        let namespace_source = if memory { uuid::Uuid::new_v4().to_string() } else { location.to_string_lossy().into_owned() };
        let checkpoint_namespace = hex(&Sha256::digest(namespace_source.as_bytes()))[..32].to_owned();
        if !memory
            && let Some(parent) = location.parent() {
                std::fs::create_dir_all(parent)?;
            }
        let conn = if memory { Connection::open_in_memory()? } else { Connection::open(&location)? };
        conn.set_prepared_statement_cache_capacity(256);
        // Without WAL a reader blocks a writer, and we do both on every turn.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        conn.query_row("PRAGMA mmap_size = 268435456", [], |_| Ok(())).optional()?;
        // NORMAL only syncs at checkpoint; with WAL a crash can lose the tail of
        // the log but cannot corrupt the database.
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON")?;
        conn.execute_batch(schema::SCHEMA)?;
        let search_result_key = load_search_result_key(&conn)?;
        migrate(&conn)?;
        crate::subagent_runs::install(&conn)?;
        let mut warned = false;
        let statements = schema::RETIRED_INDEXES
            .iter()
            .map(|index| format!("DROP INDEX IF EXISTS {index}"))
            .chain(schema::OPTIONAL_INDEXES.iter().map(|index| format!("CREATE INDEX IF NOT EXISTS {index}")))
            .chain(std::iter::once(schema::THREAD_DELETIONS_TABLE.to_owned()));
        for statement in statements {
            if let Err(error) = conn.execute_batch(&statement)
                && !warned {
                    tracing::warn!(%error, "[store] could not build optional indexes or tables; will retry on next open");
                    warned = true;
                }
        }
        let thread_deletes = ThreadDeletes::new(&conn)?;
        let mut store = Store {
            conn,
            location,
            checkpoint_namespace,
            search_result_key,
            thread_deletes,
            closed: false,
            projects_cache: None,
            project_cache: HashMap::new(),
            queued_thread_ids_cache: None,
            thread_cache: IndexMap::new(),
            started_this_run: HashSet::new(),
            fallback_titled_this_run: HashSet::new(),
            sidebar: SidebarCache::default(),
            sidebar_settings_cache: None,
            replay_cache: IndexMap::new(),
            replay_cache_bytes: 0,
            oversized_release_at: None,
            unsaved_replays: IndexMap::new(),
            unsaved_replay_bytes: 0,
            replay_write_at: None,
            search_snapshots: IndexMap::new(),
            search_revision: 0,
            ephemeral_threads: HashSet::new(),
            history_delta_runs: HashMap::new(),
        };
        store.purge_ephemeral_threads()?;
        // What is still ephemeral now belongs to a sub-agent, and stays out of search.
        let ephemeral: Vec<String> = store.strings("SELECT id FROM threads WHERE ephemeral = 1", [])?;
        store.ephemeral_threads.extend(ephemeral);
        store.conn.execute_batch("UPDATE queued_turns SET state = 'queued', intent = 'normal' WHERE state = 'dispatching'")?;
        // Older builds appended every queue change to a log nothing read.
        store.conn.execute(
            "DELETE FROM queued_turn_events WHERE seq IN (SELECT seq FROM queued_turn_events ORDER BY seq LIMIT ?)",
            [QUEUED_TURN_LOG_DRAIN_BATCH],
        )?;
        let completed: HashSet<String> = store.strings("SELECT name FROM schema_migrations", [])?.into_iter().collect();
        let rebuild = DerivedIndexRebuild {
            search: !completed.contains(schema::SEARCH_INDEX_VERSION),
            usage: !completed.contains(schema::USAGE_INDEX_VERSION),
            inbox: !completed.contains(schema::INBOX_INDEX_VERSION),
            user_submission: !completed.contains(schema::USER_SUBMISSION_INDEX_VERSION),
            turn_diff: !completed.contains(schema::TURN_DIFF_INDEX_VERSION),
            recovery: !completed.contains(schema::RECOVERY_STATE_VERSION),
        };
        if rebuild.any() {
            store.rebuild_derived_indexes(rebuild)?;
        }
        for version in [schema::CHRONOLOGICAL_REPLAY_SNAPSHOTS_VERSION, schema::TOKEN_COUNT_REPLAY_SNAPSHOTS_VERSION] {
            if !completed.contains(version) {
                store.tx(|store| {
                    store.conn.execute_batch("DELETE FROM thread_replay_snapshots")?;
                    store.conn.execute("INSERT OR REPLACE INTO schema_migrations (name) VALUES (?)", [version])?;
                    Ok(())
                })?;
            }
        }
        if !completed.contains(schema::BOUNDED_REPLAY_SNAPSHOTS_VERSION) {
            store.tx(|store| {
                store.conn.execute_batch(
                    "DELETE FROM thread_replay_snapshots
                     WHERE thread_id IN (SELECT id FROM threads WHERE closed_at IS NOT NULL)",
                )?;
                store.prune_replay_snapshots()?;
                store.conn.execute(
                    "INSERT OR REPLACE INTO schema_migrations (name) VALUES (?)",
                    [schema::BOUNDED_REPLAY_SNAPSHOTS_VERSION],
                )?;
                Ok(())
            })?;
        }
        store.check_history_index_watermark()?;
        Ok(store)
    }

    pub fn location(&self) -> &Path {
        &self.location
    }

    /// Namespaces this database's checkpoint refs in shared repositories.
    pub fn checkpoint_namespace(&self) -> &str {
        &self.checkpoint_namespace
    }

    /// Raw access for maintenance commands and tests.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Writes waiting replays and the history-index watermark, then closes.
    pub fn close(mut self) -> Result<()> {
        self.closed = true;
        self.search_snapshots.clear();
        let waiting: Vec<String> = self.unsaved_replays.keys().cloned().collect();
        for thread_id in waiting {
            self.write_unsaved_replay(&thread_id);
        }
        // Every row so far was indexed as it landed. A failed write only costs the
        // next start a rebuild of recently written threads.
        if let Ok(last) = self.last_event_seq() {
            let _ = self.write_app_setting(settings::HISTORY_INDEX_THROUGH, &last.to_string());
        }
        let Store { conn, .. } = self;
        conn.close().map_err(|(_, error)| error.into())
    }

    /// Run `action` in one transaction (a savepoint when one is already open, so
    /// a batched append and the append it wraps nest). Caches written inside are
    /// the caller's to undo on failure; the history delta runs are cleared here.
    pub(crate) fn tx<T>(&mut self, action: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let nested = !self.conn.is_autocommit();
        self.conn.execute_batch(if nested { "SAVEPOINT store_tx" } else { "BEGIN IMMEDIATE" })?;
        let result = action(self).and_then(|value| {
            self.conn.execute_batch(if nested { "RELEASE store_tx" } else { "COMMIT" })?;
            Ok(value)
        });
        if result.is_err() {
            // A rolled-back delta took its index rows with it.
            self.history_delta_runs.clear();
            // SQLite may have rolled the transaction back itself (a full disk, an I/O error).
            if nested {
                let _ = self.conn.execute_batch("ROLLBACK TO store_tx; RELEASE store_tx");
            } else if !self.conn.is_autocommit() {
                let _ = self.conn.execute_batch("ROLLBACK");
            }
        }
        result
    }

    pub(crate) fn strings(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare_cached(sql)?;
        let rows = statement.query_map(params, |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn exists(&self, sql: &str, params: impl rusqlite::Params) -> Result<bool> {
        Ok(self.conn.prepare_cached(sql)?.query_row(params, |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Whether the chat was deleted and its rows are still being removed.
    pub(crate) fn deleting(&self, thread_id: &str) -> bool {
        self.thread_deletes.is_pending(thread_id)
    }

    fn last_event_seq(&self) -> Result<i64> {
        let seq: Option<i64> = self.conn.prepare_cached("SELECT MAX(seq) FROM events")?.query_row([], |row| row.get(0))?;
        Ok(seq.unwrap_or(0))
    }

    /// A thread written by a build without the history index has rows the index
    /// never saw. Rows above the recorded watermark name those threads; they lose
    /// their complete mark and are indexed again from the log on their next open.
    fn check_history_index_watermark(&mut self) -> Result<()> {
        let recorded = self.app_setting(settings::HISTORY_INDEX_THROUGH)?;
        let through = recorded.as_deref().and_then(|value| value.parse::<i64>().ok());
        let last = self.last_event_seq()?;
        if through == Some(last) {
            return Ok(());
        }
        self.tx(|store| {
            match through {
                None => {
                    store.conn.execute("DELETE FROM history_keys WHERE key = ?", [HISTORY_INDEX_COMPLETE_KEY])?;
                }
                Some(through) if last > through => {
                    // A short gap reads just its rows by sequence; a long one walks the thread index.
                    let events = if (last - through) * 16 <= last { "events NOT INDEXED" } else { "events" };
                    store.conn.execute(
                        &format!(
                            "DELETE FROM history_keys WHERE key = ? AND thread_id IN
                               (SELECT DISTINCT thread_id FROM {events} WHERE seq > ?)"
                        ),
                        params![HISTORY_INDEX_COMPLETE_KEY, through],
                    )?;
                }
                Some(_) => {}
            }
            store.write_app_setting(settings::HISTORY_INDEX_THROUGH, &last.to_string())
        })
    }

    /// Side chats do not survive a restart. Sub-agent chats do: their owner's
    /// transcript points at them.
    fn purge_ephemeral_threads(&mut self) -> Result<()> {
        if !self.exists("SELECT 1 FROM threads WHERE ephemeral = 1 AND owner_thread_id IS NULL LIMIT 1", [])? {
            return Ok(());
        }
        self.tx(|store| {
            let purge = "(SELECT id FROM threads WHERE ephemeral = 1 AND owner_thread_id IS NULL)";
            let mut sql = String::new();
            for table in [
                "session_search",
                "events",
                "checkpoints",
                "restore_undos",
                "diff_decisions",
                "design_runs",
                "history_keys",
                "history_state_events",
            ] {
                sql.push_str(&format!("DELETE FROM {table} WHERE thread_id IN {purge};\n"));
            }
            sql.push_str("DELETE FROM threads WHERE ephemeral = 1 AND owner_thread_id IS NULL;");
            store.conn.execute_batch(&sql)?;
            Ok(())
        })
    }

    /// After a rollback the caller ran outside [`Store::tx`]: drop what the
    /// rolled-back writes left in memory.
    pub fn forget_uncommitted_writes(&mut self) {
        self.history_delta_runs.clear();
        self.thread_cache.clear();
        self.invalidate_sidebar_threads();
        self.search_revision += 1;
        let stale: Vec<String> = self.replay_cache.keys().cloned().collect();
        for thread_id in stale {
            if let Some(cached) = self.replay_cache.get_mut(&thread_id) {
                cached.tail = false;
            }
        }
    }

    /// When the owner must call [`Store::run_maintenance`] next: a deferred
    /// replay write or the release of an oversized cached replay.
    pub fn next_maintenance_at(&self) -> Option<Instant> {
        match (self.replay_write_at, self.oversized_release_at) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        }
    }

    /// Runs the timed work that is due (the TS build's `setTimeout`s).
    pub fn run_maintenance(&mut self, now: Instant) {
        if self.replay_write_at.is_some_and(|at| at <= now) {
            self.replay_write_at = None;
            if let Some(oldest) = self.unsaved_replays.keys().next().cloned() {
                self.write_unsaved_replay(&oldest);
            }
            self.schedule_replay_write(now);
        }
        if self.oversized_release_at.is_some_and(|at| at <= now) {
            self.oversized_release_at = None;
            self.release_idle_oversized_replays(now);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn load_search_result_key(conn: &Connection) -> Result<[u8; 32]> {
    let mut fresh = [0u8; 32];
    getrandom::fill(&mut fresh).map_err(|error| StoreError::Other(error.to_string()))?;
    conn.execute(
        "INSERT OR IGNORE INTO app_settings (key, value) VALUES (?, ?)",
        params![settings::SEARCH_RESULT_KEY, URL_SAFE_NO_PAD.encode(fresh)],
    )?;
    let value: String =
        conn.query_row("SELECT value FROM app_settings WHERE key = ?", [settings::SEARCH_RESULT_KEY], |row| row.get(0))?;
    let decoded = URL_SAFE_NO_PAD.decode(value.trim_end_matches('=')).map_err(|_| StoreError::SearchKeyInvalid)?;
    decoded.try_into().map_err(|_| StoreError::SearchKeyInvalid)
}

/// Bring a database written by an older build up to the current shape.
fn migrate(conn: &Connection) -> Result<()> {
    let mut columns_by_table: HashMap<&str, HashSet<String>> = HashMap::new();
    for (table, column, definition) in schema::ADDED_COLUMNS {
        let columns = match columns_by_table.entry(table) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let names = conn
                    .prepare(&format!("PRAGMA table_info({table})"))?
                    .query_map([], |row| row.get::<_, String>("name"))?
                    .collect::<Result<HashSet<_>, _>>()?;
                entry.insert(names)
            }
        };
        if columns.contains(*column) {
            continue;
        }
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"))?;
        columns.insert((*column).to_owned());
    }
    conn.execute_batch("UPDATE threads SET last_active_at = created_at WHERE last_active_at = 0")?;
    Ok(())
}
