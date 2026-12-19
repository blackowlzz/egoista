//! The one shape every engine is driven through (port of the `AgentSession` / `ProviderRuntime`
//! types in `apps/server/src/adapters.ts`). The orchestrator never learns which provider it talks
//! to: adding an engine means a new `ProviderRuntime` impl, not a change to session handling.
use async_trait::async_trait;
use egoista_contracts as c;
use serde_json::Value;
use tokio::sync::mpsc;

pub type Result<T> = std::result::Result<T, AdapterError>;

#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    /// The provider has no saved conversation for this chat (TS: `code: 'provider_session_missing'`).
    #[error("provider session missing")]
    ProviderSessionMissing,
    #[error("{0} is not supported by this engine")]
    Unsupported(&'static str),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    pub instructions: Option<String>,
    pub model: Option<String>,
    pub service_tier: Option<String>,
    pub effort: Option<String>,
    pub approval: Option<c::ApprovalMode>,
    /// Built-in ACP agent or user-owned harness source to launch.
    pub agent: Option<String>,
    /// Provider-owned history should not retain product-internal background work.
    pub ephemeral: bool,
    /// Run in a private git worktree instead of the project folder.
    pub isolate: bool,
    pub base_ref: Option<String>,
    pub context: Option<c::ProviderContextSettings>,
    pub runtime: Option<String>,
    pub mcp_servers: Vec<c::McpServerConfig>,
    pub mcp_credentials: std::collections::HashMap<String, String>,
    /// Server-owned, opaque provider resume identity (separate from the stable thread id).
    pub provider_session_id: Option<String>,
    /// Opaque adapter-owned state, validated only by the adapter that wrote it.
    pub resume_state: Option<Value>,
    /// Folder of the skills shipped with the app (Claude Code plugin layout).
    pub skill_plugin: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    pub model: Option<String>,
    pub service_tier: Option<String>,
    pub effort: Option<String>,
    /// Plan first: explore and write a plan, change no files.
    pub plan: bool,
}

/// Everything a live session reports besides plain domain events. The TS `on(...)` listeners
/// become one channel so the orchestrator owns a single `select!` loop per session.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // DomainEvent dominates; boxing it would cost an allocation per delta
pub enum SessionEvent {
    Domain(c::DomainEvent),
    Log(String),
    McpOAuth { server_id: String, login_id: String, success: bool, error: Option<String> },
    UsageChanged,
    LimitsUpdated(Vec<c::ProviderLimit>),
    McpChanged,
    CommandsChanged,
    BackgroundWorkChanged,
    BackgroundTasksLost(Vec<String>),
    /// The session cannot accept more work; its terminal events were already emitted.
    Disconnected,
    ProviderSessionId(String),
    /// The account the session runs as is signed out; re-read its sign-in once.
    SignedOut,
}

pub struct SessionHandle {
    pub thread: c::Thread,
    pub session: Box<dyn AgentSession>,
    pub events: mpsc::UnboundedReceiver<SessionEvent>,
}

#[derive(Debug, Clone)]
pub struct SavedSession {
    pub provider_session_id: String,
    /// That account's folder; None for the default account.
    pub account_home: Option<String>,
}

#[async_trait]
pub trait AgentSession: Send + Sync {
    fn capabilities(&self) -> &c::Capabilities;
    /// Credential-free state persisted at completed-turn boundaries, never per delta.
    fn snapshot(&self) -> Option<Value> { None }
    /// Longest prompt in UTF-16 code units one turn can carry (engines that pass it on argv).
    fn prompt_limit(&self) -> Option<usize> { None }
    async fn model_context_window(&self, _model: Option<&str>) -> Option<u64> { None }
    async fn prepare_turn(&self, _thread_id: &str, _o: &TurnOptions) -> Result<()> { Ok(()) }
    async fn send_turn(&self, thread_id: &str, text: &str, attachments: &[String], o: &TurnOptions) -> Result<String>;
    async fn steer(&self, _thread_id: &str, _text: &str, _attachments: &[String]) -> Result<()> {
        Err(AdapterError::Unsupported("steer"))
    }
    async fn interrupt(&self, thread_id: &str) -> Result<()>;
    async fn list_mcp_servers(&self, _thread_id: Option<&str>) -> Result<Vec<c::McpServer>> { Ok(vec![]) }
    fn is_mcp_loading(&self, _thread_id: Option<&str>) -> bool { false }
    async fn reload_mcp_servers(&self, _thread_id: &str, _servers: &[c::McpServerConfig],
        _credentials: &std::collections::HashMap<String, String>) -> Result<()> { Err(AdapterError::Unsupported("reload_mcp_servers")) }
    /// Returns (login_id, auth_url).
    async fn start_mcp_oauth(&self, _server_id: &str, _thread_id: &str) -> Result<(String, String)> {
        Err(AdapterError::Unsupported("start_mcp_oauth"))
    }
    async fn sign_out_mcp_server(&self, _server_id: &str, _thread_id: &str) -> Result<()> { Err(AdapterError::Unsupported("sign_out_mcp_server")) }
    async fn reconnect_mcp_server(&self, _server_id: &str, _thread_id: &str) -> Result<()> { Err(AdapterError::Unsupported("reconnect_mcp_server")) }
    async fn list_commands(&self, _thread_id: Option<&str>) -> Result<Vec<c::ProviderCommand>> { Ok(vec![]) }
    /// False when the live session negotiated no way to reload it.
    fn resumable(&self) -> Option<bool> { None }
    fn has_background_work(&self) -> bool { false }
    fn respond_to_approval(&self, approval_id: &str, decision: c::ApprovalDecision);
    fn respond_to_user_input(&self, _request_id: &str, _answers: std::collections::HashMap<String, Vec<String>>) {}
    async fn set_approval(&self, _approval: c::ApprovalMode) -> Result<()> { Err(AdapterError::Unsupported("set_approval")) }
    async fn dispose(&self);
}

#[async_trait]
pub trait ProviderRuntime: Send + Sync {
    async fn start(&self, workspace: &std::path::Path, o: StartOptions) -> Result<SessionHandle>;
    async fn resume(&self, _thread_id: &str, _workspace: &std::path::Path, _o: StartOptions) -> Result<SessionHandle> {
        Err(AdapterError::Unsupported("resume"))
    }
    /// New session holding the conversation of a saved one. Absent where the provider cannot.
    async fn fork(&self, _workspace: &std::path::Path, _from: SavedSession, _o: StartOptions) -> Result<SessionHandle> {
        Err(AdapterError::Unsupported("fork"))
    }
    /// `agent`: ACP agent / harness id. `refresh`: caller keeps an earlier list if this read fails.
    async fn list_models(&self, agent: Option<&str>, refresh: bool, runtime: Option<&str>) -> Result<Vec<c::Model>>;
}
