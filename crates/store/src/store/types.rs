//! The records the store hands out, shaped like the TS `Stored*` types.

use egoista_contracts::{ApprovalMode, ProviderId, ThreadLifecycle, Usage};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredProject {
    pub path: String,
    pub name: String,
    /// Pinned to the top of the rail.
    pub pinned: bool,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContinuedChanges {
    Carried,
    Kept,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoredThread {
    pub id: String,
    #[serde(rename = "projectPath")]
    pub project_path: String,
    pub provider: ProviderId,
    /// ACP agent or custom harness id, when one owns the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(rename = "connectionId", skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// The provider account this chat is pinned to; `None` is the default account.
    #[serde(rename = "accountId", skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Opaque provider-owned resume identity. Never used as the thread id.
    #[serde(rename = "providerSessionId", skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    pub title: String,
    pub pinned: bool,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "closedAt", skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    #[serde(rename = "worktreePath", skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(rename = "worktreeBranch", skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    pub lifecycle: ThreadLifecycle,
    pub unread: bool,
    #[serde(rename = "lastActiveAt")]
    pub last_active_at: i64,
    /// Temporary fork owned by Side chat, or a sub-agent chat; never listed.
    pub ephemeral: bool,
    #[serde(rename = "parentThreadId", skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(rename = "ownerThreadId", skip_serializing_if = "Option::is_none")]
    pub owner_thread_id: Option<String>,
    #[serde(rename = "continuedFrom", skip_serializing_if = "Option::is_none")]
    pub continued_from: Option<String>,
    #[serde(rename = "continuedChanges", skip_serializing_if = "Option::is_none")]
    pub continued_changes: Option<ContinuedChanges>,
}

/// What `addThread` takes: the caller's fields; the store fills in the rest.
#[derive(Clone, Debug)]
pub struct NewThread {
    pub id: String,
    pub project_path: String,
    pub provider: ProviderId,
    pub agent: Option<String>,
    pub connection_id: Option<String>,
    pub account_id: Option<String>,
    pub provider_session_id: Option<String>,
    pub title: String,
    pub created_at: Option<i64>,
    pub closed_at: Option<i64>,
    pub worktree_path: Option<String>,
    pub worktree_branch: Option<String>,
    pub ephemeral: bool,
    pub parent_thread_id: Option<String>,
    pub owner_thread_id: Option<String>,
    pub continued_from: Option<String>,
    pub continued_changes: Option<ContinuedChanges>,
}

/// Only the fields sent by `projects.list`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoredSidebarThread {
    pub id: String,
    #[serde(rename = "projectPath")]
    pub project_path: String,
    pub provider: ProviderId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(rename = "connectionId", skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(rename = "accountId", skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    pub title: String,
    pub pinned: bool,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "closedAt", skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    #[serde(rename = "worktreePath", skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(rename = "worktreeBranch", skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    pub lifecycle: ThreadLifecycle,
    pub unread: bool,
    #[serde(rename = "continuedFrom", skip_serializing_if = "Option::is_none")]
    pub continued_from: Option<String>,
    /// The model of the chat's shared setup, from `thread_settings`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(rename = "lastActiveAt")]
    pub last_active_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredCheckpoint {
    pub id: i64,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    /// Where in the conversation this belongs, so both halves roll back together.
    pub seq: i64,
    /// An unreferenced git commit holding the working tree.
    pub commit: String,
    pub label: String,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoredUsageEvent {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    pub provider: ProviderId,
    #[serde(rename = "accountId", skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    pub at: i64,
    pub usage: Usage,
}

/// What a queued prompt runs with (`TurnOptions` of `adapters.ts`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(rename = "serviceTier", default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuedTurnIntent {
    Normal,
    Steer,
}

impl QueuedTurnIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Steer => "steer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueChannel {
    Main,
    Side,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredQueuedTurn {
    pub id: String,
    #[serde(rename = "threadId")]
    pub thread_id: String,
    #[serde(rename = "clientSubmissionId", skip_serializing_if = "Option::is_none")]
    pub client_submission_id: Option<String>,
    pub text: String,
    pub attachments: Vec<String>,
    pub options: TurnOptions,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    pub intent: QueuedTurnIntent,
    /// Rows written before the channel was persisted omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<QueueChannel>,
}

/// The JSON a queued turn row keeps in `payload`.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct QueuedTurnPayload {
    pub text: String,
    pub attachments: Vec<String>,
    pub options: TurnOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<QueueChannel>,
}

/// One provider account as stored. `label` is absent only on a default account's
/// row that was never renamed; `home` is set only for a folder the user brought.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredProviderAccount {
    pub provider: ProviderId,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    pub managed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    /// New chats with this provider start on it.
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderAccountSnapshotKind {
    Limits,
    Models,
}

impl ProviderAccountSnapshotKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Limits => "limits",
            Self::Models => "models",
        }
    }
}

/// A local provider transcript (`ProviderHistorySession` of `provider-history.ts`).
/// Fields this build does not know round-trip through `extra`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderHistorySession {
    pub id: String,
    #[serde(rename = "workspacePath")]
    pub workspace_path: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named: Option<bool>,
    #[serde(rename = "createdAt")]
    pub created_at: f64,
    #[serde(rename = "updatedAt")]
    pub updated_at: f64,
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalMode>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderHistoryRecord {
    pub provider: ProviderId,
    pub thread_id: String,
    pub session: ProviderHistorySession,
    pub loaded_revision: Option<String>,
}

/// One transcript's listing as its history source reported it; `None` lists no session.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderHistoryListing {
    pub revision: String,
    pub session: Option<ProviderHistorySession>,
}

/// The event seq a client resumes from, and the exact stored JSON for its push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerializedEventAppend {
    pub seq: i64,
    pub serialized_event: std::sync::Arc<str>,
}

#[derive(Clone, Debug, Default)]
pub struct SessionSearchOptions {
    pub query: String,
    pub project_path: Option<String>,
    pub provider: Option<ProviderId>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionSearchPage {
    pub results: Vec<egoista_contracts::SessionSearchResult>,
    #[serde(rename = "nextCursor")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorktreeRecord {
    #[serde(rename = "threadId")]
    pub thread_id: String,
    pub path: String,
    pub branch: String,
    #[serde(rename = "repoPath")]
    pub repo_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HistoryStorage {
    #[serde(rename = "databaseBytes")]
    pub database_bytes: u64,
    #[serde(rename = "walBytes")]
    pub wal_bytes: u64,
    #[serde(rename = "reclaimableBytes")]
    pub reclaimable_bytes: i64,
    pub threads: i64,
    #[serde(rename = "closedThreads")]
    pub closed_threads: i64,
    pub events: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointReference {
    pub thread_id: String,
    pub project_path: String,
    pub worktree_path: Option<String>,
    /// Saved order.
    pub commits: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreUndo {
    pub commit: String,
    /// The files the restore put back; `None` for an older row (the whole folder).
    pub files: Option<Vec<String>>,
}

/// Where a chat moves when it changes provider.
#[derive(Clone, Debug)]
pub struct ProviderMove {
    pub provider: ProviderId,
    pub agent: Option<String>,
    pub account_id: Option<String>,
    pub provider_session_id: String,
    /// The new session started as a copy of the one the chat leaves.
    pub carried: bool,
}

/// An imported chat's header (`addImportedThread`).
#[derive(Clone, Debug, Default)]
pub struct ImportedChat {
    pub title: String,
    pub project_path: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived: bool,
    pub revision: String,
    pub provider_session_id: Option<String>,
}

/// One provider transcript entry: its stable key and the event it maps to.
#[derive(Clone, Debug)]
pub struct KeyedEvent {
    pub key: String,
    pub event: egoista_contracts::DomainEvent,
}

impl NewThread {
    pub fn new(id: impl Into<String>, project_path: impl Into<String>, provider: ProviderId, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            project_path: project_path.into(),
            provider,
            agent: None,
            connection_id: None,
            account_id: None,
            provider_session_id: None,
            title: title.into(),
            created_at: None,
            closed_at: None,
            worktree_path: None,
            worktree_branch: None,
            ephemeral: false,
            parent_thread_id: None,
            owner_thread_id: None,
            continued_from: None,
            continued_changes: None,
        }
    }
}
