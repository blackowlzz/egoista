//! The SQL schema, byte-for-byte the TS `store.ts`/`subagent-runs.ts`/`thread-deletes.ts`
//! one, so a database written by either build opens unchanged in the other.

pub const SESSION_SEARCH_TABLE: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS session_search USING fts5 (
  thread_id UNINDEXED,
  event_seq UNINDEXED,
  turn_id UNINDEXED,
  created_at UNINDEXED,
  text,
  tokenize = 'unicode61'
);"#;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
  path       TEXT PRIMARY KEY,
  name       TEXT NOT NULL,
  pinned     INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS threads (
  id           TEXT PRIMARY KEY,
  project_path TEXT NOT NULL,
  provider     TEXT NOT NULL,
  agent        TEXT,
  connection_id TEXT,
  account_id   TEXT,
  provider_session_id TEXT,
  title        TEXT NOT NULL,
  provisional_title TEXT,
  pinned       INTEGER NOT NULL DEFAULT 0,
  created_at   INTEGER NOT NULL,
  closed_at    INTEGER,
  worktree_path   TEXT,
  worktree_branch TEXT,
  lifecycle_state  TEXT NOT NULL DEFAULT 'active'
    CHECK (lifecycle_state IN ('active', 'settled', 'snoozed')),
  lifecycle_at     INTEGER,
  lifecycle_reason TEXT,
  wake_at          INTEGER,
  keep_active      INTEGER NOT NULL DEFAULT 0,
  woke_at          INTEGER,
  unread           INTEGER NOT NULL DEFAULT 0,
  last_active_at   INTEGER NOT NULL,
  ephemeral        INTEGER NOT NULL DEFAULT 0,
  parent_thread_id TEXT,
  owner_thread_id  TEXT,
  continued_from   TEXT,
  continue_context_pending INTEGER NOT NULL DEFAULT 0,
  continued_changes       TEXT,
  handover_pending        INTEGER NOT NULL DEFAULT 0,
  restore_context_pending INTEGER NOT NULL DEFAULT 0,
  restored_at             INTEGER,
  history_rewrite_after   INTEGER,
  history_rewrite_through INTEGER
);

CREATE TABLE IF NOT EXISTS sidebar_settings (
  id               INTEGER PRIMARY KEY CHECK (id = 1),
  mode             TEXT NOT NULL CHECK (mode IN ('classic', 'inbox')),
  auto_settle_days INTEGER CHECK (auto_settle_days BETWEEN 1 AND 90)
);

CREATE TABLE IF NOT EXISTS provider_history (
  provider TEXT NOT NULL,
  session_id TEXT NOT NULL,
  thread_id TEXT NOT NULL UNIQUE,
  metadata TEXT NOT NULL,
  loaded_revision TEXT,
  PRIMARY KEY (provider, session_id)
);

CREATE TABLE IF NOT EXISTS provider_history_events (
  thread_id TEXT NOT NULL,
  event_key TEXT NOT NULL,
  event_seq INTEGER NOT NULL REFERENCES events(seq) ON DELETE CASCADE,
  active INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (thread_id, event_seq)
);

-- What a history source last listed for one saved transcript, so a restart does
-- not read every transcript again. Locator and revision are opaque source keys;
-- a NULL session means the transcript lists no session.
CREATE TABLE IF NOT EXISTS provider_history_metadata (
  provider TEXT NOT NULL,
  locator  TEXT NOT NULL,
  revision TEXT NOT NULL,
  session  TEXT,
  PRIMARY KEY (provider, locator)
) WITHOUT ROWID;

INSERT OR IGNORE INTO sidebar_settings (id, mode, auto_settle_days) VALUES (1, 'classic', 3);

CREATE TABLE IF NOT EXISTS events (
  seq       INTEGER PRIMARY KEY AUTOINCREMENT,
  thread_id TEXT NOT NULL,
  at        INTEGER NOT NULL,
  payload   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_events (
  event_seq  INTEGER PRIMARY KEY REFERENCES events(seq) ON DELETE CASCADE,
  thread_id  TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  at         INTEGER NOT NULL,
  payload    TEXT NOT NULL,
  provider   TEXT,
  account_id TEXT
);

CREATE TABLE IF NOT EXISTS inbox_events (
  event_seq INTEGER PRIMARY KEY REFERENCES events(seq) ON DELETE CASCADE,
  thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  payload   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS user_submission_items (
  thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  item_id   TEXT NOT NULL,
  event_seq INTEGER NOT NULL REFERENCES events(seq) ON DELETE CASCADE,
  PRIMARY KEY (thread_id, item_id)
);

CREATE TABLE IF NOT EXISTS turn_diff_events (
  event_seq INTEGER PRIMARY KEY REFERENCES events(seq) ON DELETE CASCADE,
  thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  turn_id   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS recovery_lifecycles (
  thread_id     TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  lifecycle_key TEXT NOT NULL,
  event_type    TEXT,
  started_seq   INTEGER REFERENCES events(seq) ON DELETE SET NULL,
  terminal_seq  INTEGER REFERENCES events(seq) ON DELETE SET NULL,
  payload       TEXT,
  PRIMARY KEY (thread_id, lifecycle_key)
);

CREATE TABLE IF NOT EXISTS recovery_errors (
  thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  event_seq INTEGER NOT NULL REFERENCES events(seq) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS queued_turn_events (
  seq       INTEGER PRIMARY KEY AUTOINCREMENT,
  thread_id TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  queue_id  TEXT,
  at        INTEGER NOT NULL,
  mutation  TEXT NOT NULL,
  payload   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS queued_turns (
  thread_id            TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
  queue_id             TEXT NOT NULL,
  client_submission_id TEXT,
  position             INTEGER NOT NULL,
  state                TEXT NOT NULL CHECK (state IN ('queued', 'dispatching')),
  intent               TEXT NOT NULL CHECK (intent IN ('normal', 'steer')),
  payload              TEXT NOT NULL,
  created_at           INTEGER NOT NULL,
  PRIMARY KEY (thread_id, queue_id)
);

CREATE TABLE IF NOT EXISTS checkpoints (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  thread_id  TEXT NOT NULL,
  seq        INTEGER NOT NULL,
  commit_sha TEXT NOT NULL,
  label      TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS checkpoint_repositories (
  path TEXT PRIMARY KEY
);

CREATE TABLE IF NOT EXISTS restore_undos (
  token            TEXT PRIMARY KEY,
  thread_id        TEXT NOT NULL UNIQUE,
  checkpoint_seq   INTEGER NOT NULL,
  snapshot_commit  TEXT NOT NULL,
  events_json      TEXT NOT NULL,
  checkpoints_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS thread_replay_snapshots (
  thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  seq       INTEGER NOT NULL,
  payload   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS thread_runtime_state (
  thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  payload   TEXT NOT NULL
);

-- Provider sessions a chat ran on before it moved to another provider. They
-- stay the chat's own: provider history neither imports them as chats of
-- their own nor reads them into the chat again. Kept after the chat is
-- deleted, like any deleted chat's saved session.
CREATE TABLE IF NOT EXISTS left_provider_sessions (
  provider   TEXT NOT NULL,
  session_id TEXT NOT NULL,
  thread_id  TEXT NOT NULL,
  left_at    INTEGER NOT NULL,
  PRIMARY KEY (provider, session_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS history_keys (
  thread_id TEXT NOT NULL,
  key       TEXT NOT NULL,
  first_seq INTEGER NOT NULL,
  PRIMARY KEY (thread_id, key)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS history_state_events (
  thread_id TEXT NOT NULL,
  type      TEXT NOT NULL,
  seq       INTEGER NOT NULL,
  PRIMARY KEY (thread_id, type, seq)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS schema_migrations (
  name TEXT PRIMARY KEY
);


CREATE VIRTUAL TABLE IF NOT EXISTS session_search USING fts5 (
  thread_id UNINDEXED,
  event_seq UNINDEXED,
  turn_id UNINDEXED,
  created_at UNINDEXED,
  text,
  tokenize = 'unicode61'
);

CREATE TABLE IF NOT EXISTS diff_decisions (
  thread_id TEXT NOT NULL,
  target_id TEXT NOT NULL,
  decision  TEXT NOT NULL CHECK (decision IN ('accept', 'reject')),
  PRIMARY KEY (thread_id, target_id)
);

CREATE TABLE IF NOT EXISTS design_runs (
  thread_id TEXT PRIMARY KEY,
  payload   TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS thread_approvals (
  thread_id TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  mode TEXT NOT NULL
);

-- What a chat's next turn runs with, shared by every client. NULL is the source's default.
CREATE TABLE IF NOT EXISTS thread_settings (
  thread_id    TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
  model        TEXT,
  effort       TEXT,
  service_tier TEXT
);

CREATE TABLE IF NOT EXISTS app_settings (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

-- Provider accounts beyond the CLI's own. The default account gets a row only
-- for a label or identity of its own. A managed account's folder is derived
-- from the data folder, so only a folder the user brought is stored in home.
-- No credential ever lands here; the vendor CLI keeps those in its folder.
CREATE TABLE IF NOT EXISTS provider_accounts (
  provider   TEXT NOT NULL,
  id         TEXT NOT NULL,
  label      TEXT,
  home       TEXT,
  managed    INTEGER NOT NULL DEFAULT 0,
  email      TEXT,
  plan       TEXT,
  created_at INTEGER NOT NULL,
  active     INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (provider, id)
) WITHOUT ROWID;

-- What an account's own controls keep across restarts, as they serialized it:
-- its last plan limits and model lists. Removed with the account.
CREATE TABLE IF NOT EXISTS provider_account_snapshots (
  provider TEXT NOT NULL,
  id       TEXT NOT NULL,
  kind     TEXT NOT NULL CHECK (kind IN ('limits', 'models')),
  value    TEXT NOT NULL,
  PRIMARY KEY (provider, id, kind)
) WITHOUT ROWID;

CREATE UNIQUE INDEX IF NOT EXISTS queued_turn_submission_id
  ON queued_turns (thread_id, client_submission_id)
  WHERE client_submission_id IS NOT NULL;
"#;

pub const SUBAGENT_RUNS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS subagent_runs (
  item_id          TEXT PRIMARY KEY,
  parent_thread_id TEXT NOT NULL,
  short_id         TEXT NOT NULL,
  turn_id          TEXT NOT NULL,
  thread_id        TEXT,
  provider         TEXT NOT NULL,
  agent            TEXT,
  model            TEXT,
  name             TEXT,
  task             TEXT NOT NULL,
  state            TEXT NOT NULL,
  snapshot_json    TEXT NOT NULL,
  result_text      TEXT,
  created_at       INTEGER NOT NULL,
  finished_at      INTEGER,
  delivered_at     INTEGER,
  follow_up        TEXT,
  UNIQUE (parent_thread_id, short_id)
);
CREATE TEMP TABLE IF NOT EXISTS subagent_session_reports (
  item_id TEXT PRIMARY KEY, details TEXT NOT NULL
);
CREATE TEMP TRIGGER IF NOT EXISTS remove_subagent_session_report
AFTER DELETE ON main.subagent_runs BEGIN
  DELETE FROM subagent_session_reports WHERE item_id = OLD.item_id;
END;
CREATE TEMP TRIGGER IF NOT EXISTS reopen_subagent_session_report
AFTER UPDATE OF state ON main.subagent_runs WHEN NEW.state = 'running' BEGIN
  DELETE FROM subagent_session_reports WHERE item_id = NEW.item_id;
END;
"#;
