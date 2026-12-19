//! Schema constants and the column migrations, identical to `store.ts`.

pub use crate::schema_sql::{SCHEMA, SESSION_SEARCH_TABLE, SUBAGENT_RUNS_SCHEMA};

/// Built after the column migrations. Missing lookup indexes only affect query speed.
pub const OPTIONAL_INDEXES: &[&str] = &[
    "provider_history_event_seq ON provider_history_events (event_seq)",
    "usage_events_thread_seq ON usage_events (thread_id, event_seq)",
    "usage_events_at ON usage_events (at)",
    "inbox_events_thread_seq ON inbox_events (thread_id, event_seq)",
    "user_submission_items_event_seq ON user_submission_items (event_seq)",
    "turn_diff_events_thread_turn_seq ON turn_diff_events (thread_id, turn_id, event_seq DESC)",
    "recovery_lifecycles_open ON recovery_lifecycles (started_seq)
    WHERE started_seq IS NOT NULL AND terminal_seq IS NULL",
    // Event deletion checks each referencing column once per deleted row.
    "recovery_lifecycles_started_seq ON recovery_lifecycles (started_seq)",
    "recovery_lifecycles_terminal_seq ON recovery_lifecycles (terminal_seq)",
    "recovery_errors_event_seq ON recovery_errors (event_seq)",
    "checkpoints_by_thread ON checkpoints (thread_id, seq)",
    "events_by_thread ON events (thread_id, seq)",
    "queued_turn_events_by_thread ON queued_turn_events (thread_id, seq)",
    "queued_turns_by_thread ON queued_turns (thread_id, state, position)",
    "threads_by_project ON threads (project_path)",
    "threads_due_snooze ON threads (wake_at)
    WHERE closed_at IS NULL AND lifecycle_state = 'snoozed' AND ephemeral = 0",
    "threads_inactive ON threads (last_active_at)
    WHERE closed_at IS NULL AND lifecycle_state = 'active' AND ephemeral = 0 AND keep_active = 0",
    "threads_by_owner ON threads (owner_thread_id)
    WHERE owner_thread_id IS NOT NULL",
    "subagent_runs_by_parent ON subagent_runs (parent_thread_id, created_at)",
    "subagent_runs_by_thread ON subagent_runs (thread_id) WHERE thread_id IS NOT NULL",
];

/// Indexes an earlier build created and nothing reads any more, dropped on open.
pub const RETIRED_INDEXES: &[&str] = &["provider_history_events_by_key"];

/// Chats whose rows are still being deleted (`thread-deletes.ts`).
pub const THREAD_DELETIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS thread_deletions (
  thread_id TEXT PRIMARY KEY,
  marked_at INTEGER NOT NULL
) WITHOUT ROWID";

/// Columns added after a version shipped: the schema is for a fresh database,
/// this is for every existing one.
pub const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("usage_events", "provider", "TEXT"),
    ("usage_events", "account_id", "TEXT"),
    ("projects", "pinned", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "pinned", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "worktree_path", "TEXT"),
    ("threads", "worktree_branch", "TEXT"),
    (
        "threads",
        "lifecycle_state",
        "TEXT NOT NULL DEFAULT 'active' CHECK (lifecycle_state IN ('active', 'settled', 'snoozed'))",
    ),
    ("threads", "lifecycle_at", "INTEGER"),
    ("threads", "lifecycle_reason", "TEXT"),
    ("threads", "wake_at", "INTEGER"),
    ("threads", "keep_active", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "woke_at", "INTEGER"),
    ("threads", "unread", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "last_active_at", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "ephemeral", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "parent_thread_id", "TEXT"),
    ("threads", "owner_thread_id", "TEXT"),
    ("threads", "restore_context_pending", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "provider_session_id", "TEXT"),
    ("threads", "connection_id", "TEXT"),
    ("threads", "account_id", "TEXT"),
    ("threads", "history_rewrite_after", "INTEGER"),
    ("threads", "history_rewrite_through", "INTEGER"),
    ("threads", "restored_at", "INTEGER"),
    ("threads", "continued_from", "TEXT"),
    ("threads", "continue_context_pending", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "continued_changes", "TEXT"),
    ("threads", "handover_pending", "INTEGER NOT NULL DEFAULT 0"),
    ("threads", "provisional_title", "TEXT"),
    ("restore_undos", "files_json", "TEXT"),
];

// `schema_migrations` names: the derived indexes each build rebuilds once.
pub const SEARCH_INDEX_VERSION: &str = "session_search_v2";
pub const USAGE_INDEX_VERSION: &str = "usage_events_v1";
pub const INBOX_INDEX_VERSION: &str = "inbox_events_v2";
pub const USER_SUBMISSION_INDEX_VERSION: &str = "user_submission_items_v1";
pub const TURN_DIFF_INDEX_VERSION: &str = "turn_diff_events_v1";
pub const RECOVERY_STATE_VERSION: &str = "recovery_lifecycles_v3";
pub const BOUNDED_REPLAY_SNAPSHOTS_VERSION: &str = "bounded_replay_snapshots_v1";
pub const CHRONOLOGICAL_REPLAY_SNAPSHOTS_VERSION: &str = "chronological_replay_snapshots_v1";
pub const TOKEN_COUNT_REPLAY_SNAPSHOTS_VERSION: &str = "token_count_replay_snapshots_v1";

/// `app_settings` keys.
pub mod settings {
    pub const BACKGROUND_MODEL: &str = "background-model";
    pub const PROVIDER_CONTEXT: &str = "provider-context";
    pub const ACCOUNT_CONTEXT: &str = "provider-account-context";
    pub const PROVIDER_RUNTIME: &str = "provider-runtime";
    pub const PROVIDER_EXECUTABLE_PATHS: &str = "provider-executable-paths";
    pub const ACCOUNT_RUNTIME: &str = "provider-account-runtime";
    pub const FEEDBACK_LEDGER: &str = "feedback-ledger";
    pub const MODEL_LISTS: &str = "model-lists";
    pub const PHONE_ACCESS: &str = "phone-access";
    pub const SIMULATOR_SETTINGS: &str = "simulator-settings";
    pub const HIDDEN_MODELS: &str = "hidden-models";
    pub const PROVIDER_ROSTER: &str = "provider-roster";
    pub const COMPOSER_DEFAULTS: &str = "composer-defaults";
    pub const SCHEDULES: &str = "schedules";
    pub const SUBAGENT_OTHER_PROVIDERS: &str = "subagent-other-providers";
    pub const SUBAGENT_ACCOUNTS: &str = "subagent-accounts";
    pub const COMPUTER_USE: &str = "computer-use";
    pub const REPLY_FIRST: &str = "agent-note-reply-first";
    pub const LIMIT_SNAPSHOT: &str = "limit-snapshot";
    pub const CLI_VERSIONS: &str = "cli-versions";
    pub const INSTALL_SIGN_INS: &str = "install-sign-ins";
    /// Every row this build writes lands in the history index in the same step.
    pub const HISTORY_INDEX_THROUGH: &str = "history_index_through_v1";
    pub const SEARCH_RESULT_KEY: &str = "search_result_key_v1";
}
