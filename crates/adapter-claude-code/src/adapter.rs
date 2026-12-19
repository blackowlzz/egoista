//! The Claude Code engine as a [`ProviderRuntime`] / [`AgentSession`] (port of `adapter.ts`).
//!
//! One session keeps one `claude -p` process alive ([`crate::cli_runtime`]); the process calls
//! back for permissions and structured questions. Claude's own executable owns authentication:
//! this crate never reads a credential file.
//!
//! State lives in one `Mutex<State>` that is never held across an `.await`; message handling is
//! synchronous under that lock, and every long wait (stop deadline, MCP settle, wake timer) is a
//! task that re-checks a generation counter when it wakes.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::Duration,
};

use async_trait::async_trait;
use base64::Engine;
use egoista_adapter_api as api;
use egoista_adapter_api::{AdapterError, AgentSession, ProviderRuntime, SessionEvent, SessionHandle, StartOptions, TurnOptions};
use egoista_contracts as c;
use egoista_proc::{AccountHomeSource, platform::Env, process_env};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    account_home::{CLAUDE_ACCOUNT_HOME, with_claude_account},
    api_error::{readable_api_error, signed_out_error},
    attached_files::with_attached_file_paths,
    capabilities::CLAUDE_CAPABILITIES,
    cli_runtime::{
        ClaudeQuery, MessageStream, PermissionHandler, PluginDir, QueryError, QueryOptions, QueryRuntime, SystemPrompt,
        ToolPermissionRequest,
    },
    events::{self, PLAN_TOOL, SHELL_TOOLS, new_item, now_ms, to_domain_events},
    inventory::{ClaudeCommandHints, map_claude_commands, map_claude_mcp_servers_with},
    limits::map_claude_rate_limit_event,
    mcp::{ClaudeMcpRedactor, prepare_claude_mcp_servers},
    mcp_bootstrap::{ClaudeMcpBootstrap, activate_claude_mcp_servers, create_claude_mcp_bootstrap},
    models,
    permission_mode::permission_mode,
    subagents::ClaudeSubagents,
    tasks::{self, ClaudeTask, CronRepeat, PendingTaskTool},
};

const SUPPORTED: &str = "2.1";
/// A session start measured 5-44 s on a busy Windows machine; 15 s failed sessions that would
/// have started.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// A stopped run normally reports within a second or two; this leaves room for a busy machine.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
/// Claude starts MCP servers in the background; this long is a server still worth waiting for.
const MCP_SETTLE: Duration = Duration::from_secs(30);
const MCP_SETTLE_POLL: Duration = Duration::from_secs(1);
/// The model Claude Code names on a message it made up itself, such as an API error.
const SYNTHETIC_MODEL: &str = "<synthetic>";
const SESSION_COSTS_KEPT: usize = 1_000;
const MAX_WAKES: usize = 32;

/// The answer to the plan's ExitPlanMode call in a plan turn. Plan mode stays on and the turn
/// ends: the user reads the plan and builds it or asks for changes with their next prompt.
pub const PLAN_HANDED_OVER: &str = "The user reads this plan and answers in their next message, to build it or to ask for changes. Stay in plan mode and end your turn now in one short sentence, without repeating the plan.";

/// A start that failed. `exit_code`/`exit_detail` are set when the process ended before it
/// answered; the server names the chat's agent, what it said and where to check it.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ClaudeStartError {
    pub message: String,
    pub exit_code: Option<i32>,
    pub exit_detail: Option<String>,
}

fn err(message: impl Into<String>) -> AdapterError {
    AdapterError::Other(anyhow::anyhow!(message.into()))
}

/// How a query is created: the real process, or a fake in tests.
pub type SessionQueryFactory = Arc<
    dyn Fn(QueryOptions, Arc<dyn PermissionHandler>, Option<Arc<dyn Fn(&str) + Send + Sync>>) -> Result<(Arc<dyn QueryRuntime>, MessageStream), QueryError>
        + Send
        + Sync,
>;

pub fn process_query_factory() -> SessionQueryFactory {
    Arc::new(|options, handler, on_stderr| {
        let (q, m) = ClaudeQuery::spawn(options, Some(handler), on_stderr)?;
        Ok((q as Arc<dyn QueryRuntime>, m))
    })
}

#[derive(Clone)]
pub struct ClaudeOptions {
    /// The environment the CLI runs in; this process's when absent.
    pub environment: Option<Env>,
    /// The config folder of the account this runtime runs as. Absent: the default one.
    pub account_home: Option<String>,
    pub command: String,
    pub startup_timeout: Duration,
    pub stop_timeout: Duration,
    pub query_factory: SessionQueryFactory,
}

impl Default for ClaudeOptions {
    fn default() -> Self {
        Self {
            environment: None,
            account_home: None,
            command: "claude".into(),
            startup_timeout: STARTUP_TIMEOUT,
            stop_timeout: STOP_TIMEOUT,
            query_factory: process_query_factory(),
        }
    }
}

impl ClaudeOptions {
    fn env(&self) -> Env {
        with_claude_account(self.environment.clone().unwrap_or_else(process_env), self.account_home.as_deref())
    }
}

/// The settings of a live session that a restart or turn can change.
#[derive(Clone, Default)]
struct SessionSettings {
    instructions: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    approval: Option<c::ApprovalMode>,
    ephemeral: bool,
    mcp_servers: Vec<c::McpServerConfig>,
    mcp_credentials: HashMap<String, String>,
    context: Option<c::ProviderContextSettings>,
    plugins: Vec<String>,
}

impl From<&StartOptions> for SessionSettings {
    fn from(o: &StartOptions) -> Self {
        Self {
            instructions: o.instructions.clone(),
            model: o.model.clone(),
            effort: o.effort.clone(),
            approval: o.approval,
            ephemeral: o.ephemeral,
            mcp_servers: o.mcp_servers.clone(),
            mcp_credentials: o.mcp_credentials.clone(),
            context: o.context.clone(),
            plugins: o.skill_plugin.iter().cloned().collect(),
        }
    }
}

/// Claude Code reads the context settings from its environment: the window as a token budget it
/// clamps to the model's own, the compaction point as a percent that can only bring compaction
/// earlier. `DISABLE_AUTO_COMPACT` keeps a manual /compact working.
pub fn claude_context_environment(context: Option<&c::ProviderContextSettings>) -> Env {
    let mut env = Env::new();
    let Some(ctx) = context else { return env };
    let v = serde_json::to_value(ctx).unwrap_or(Value::Null);
    if let Some(w) = v.get("window").and_then(Value::as_f64) {
        env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), format!("{}", w as u64));
    }
    match v.get("compactAt") {
        Some(Value::String(s)) if s == "off" => {
            env.insert("DISABLE_AUTO_COMPACT".into(), "1".into());
        }
        Some(Value::Number(n)) => {
            env.insert("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), n.to_string());
        }
        _ => {}
    }
    env
}

/// claude 2.1.302 omits TaskCreate and TaskUpdate unless this is set.
fn with_todo_tools(mut env: Env) -> Env {
    env.entry("CLAUDE_CODE_ENABLE_TODO_TOOLS".into()).or_insert_with(|| "1".into());
    env
}

/// claude 2.1.332 sends MCP HTTP requests through HTTPS_PROXY or HTTP_PROXY, loopback included,
/// unless NO_PROXY names the host, so a proxy answered for the MCP servers served on 127.0.0.1.
fn with_loopback_outside_proxy(mut env: Env) -> Env {
    let keys: Vec<String> = env.keys().filter(|k| k.eq_ignore_ascii_case("no_proxy")).cloned().collect();
    let hosts: Vec<String> = keys
        .iter()
        .flat_map(|k| env[k].to_lowercase().split(|c: char| c == ',' || c.is_whitespace()).map(String::from).collect::<Vec<_>>())
        .collect();
    if hosts.iter().any(|h| h == "*" || h == "127.0.0.1") {
        return env;
    }
    let key = keys.first().cloned().unwrap_or_else(|| "NO_PROXY".into());
    let next = match env.get(&key).filter(|v| !v.is_empty()) {
        Some(cur) => format!("{cur},127.0.0.1"),
        None => "127.0.0.1".into(),
    };
    env.insert(key, next);
    env
}

const IMAGE_TYPES: &[(&str, &str)] = &[("gif", "image/gif"), ("jpeg", "image/jpeg"), ("jpg", "image/jpeg"), ("png", "image/png"), ("webp", "image/webp")];

fn image_type(file: &str) -> Option<&'static str> {
    let ext = Path::new(file).extension()?.to_str()?.to_lowercase();
    IMAGE_TYPES.iter().find(|(e, _)| *e == ext).map(|(_, m)| *m)
}

/// Builds one stream-json user message; prompts and file contents never travel on argv.
pub async fn claude_user_message(text: &str, attachments: &[String], session_id: Option<&str>) -> std::io::Result<Value> {
    let files: Vec<String> = attachments.iter().filter(|f| image_type(f).is_none()).cloned().collect();
    let mut content = vec![json!({ "type": "text", "text": with_attached_file_paths(text, &files) })];
    for file in attachments {
        if let Some(media) = image_type(file) {
            let data = base64::engine::general_purpose::STANDARD.encode(tokio::fs::read(file).await?);
            content.push(json!({ "type": "image", "source": { "type": "base64", "media_type": media, "data": data } }));
        }
    }
    let mut message = json!({
        "type": "user",
        "message": { "role": "user", "content": content },
        "parent_tool_use_id": null,
        "uuid": uuid::Uuid::new_v4().to_string(),
    });
    if let Some(s) = session_id {
        message["session_id"] = s.into();
    }
    Ok(message)
}

fn is_missing_conversation(message: &str) -> bool {
    message.to_lowercase().contains("no conversation found with session id")
}

/// Claude Code fails `--resume` of a session started in its experimental Code Mode while that
/// mode is off, and names `CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` in `--settings` as the way out.
fn is_code_mode_session(message: &str) -> bool {
    let m = message.to_lowercase();
    m.find("started in code mode").is_some_and(|i| m[i..].contains("off in this run"))
}

fn describe_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms == 60_000 {
        return "a minute".into();
    }
    if ms > 60_000 && ms.is_multiple_of(60_000) {
        return format!("{} minutes", ms / 60_000);
    }
    let s = ((ms as f64) / 1000.0).round().max(1.0) as u64;
    if s == 1 { "1 second".into() } else { format!("{s} seconds") }
}

fn process_exit_code(message: &str) -> Option<i32> {
    message.strip_prefix("Claude Code process exited with code ")?.split(|c: char| !(c.is_ascii_digit() || c == '-')).next()?.parse().ok()
}

fn last_line(text: &str) -> Option<String> {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).map(String::from)
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Start,
    Mcp,
}

// ---------------------------------------------------------------------------------------------
// State

struct PendingApproval {
    respond: oneshot::Sender<Value>,
    input: Value,
    suggestions: Vec<Value>,
    tool_use_id: String,
    request: Value,
    agent_id: Option<String>,
}

struct PendingUserInput {
    respond: oneshot::Sender<Value>,
    input: Value,
    tool_use_id: String,
    request: Value,
    agent_id: Option<String>,
}

struct StreamBlock {
    id: String,
    turn_id: String,
    message: bool,
    text: String,
    created_at: f64,
}

struct StopDeadline {
    id: u64,
    generation: u64,
    turn_id: String,
    ended: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
    /// Stop requests for this run still waiting for Claude's answer.
    asking: u32,
    /// Claude accepted a Stop of this run, so the run's end is that Stop's outcome.
    accepted: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum TurnStatus {
    Completed,
    Failed,
    Interrupted,
}

impl TurnStatus {
    fn contract(self) -> c::DomainEventStatus {
        match self {
            Self::Completed => c::DomainEventStatus::Completed,
            Self::Failed => c::DomainEventStatus::Failed,
            Self::Interrupted => c::DomainEventStatus::Interrupted,
        }
    }
}

#[derive(Default)]
struct State {
    thread_id: String,
    workspace: PathBuf,
    settings: SessionSettings,
    reported_model: Option<String>,
    session_id: Option<String>,
    resume_on_restart: bool,
    /// Resumed only with Code Mode on, which new sessions never get.
    code_mode_session: bool,
    query: Option<Arc<dyn QueryRuntime>>,
    query_generation: u64,
    session_generation: u64,
    interrupt_count: u64,
    disposed: bool,
    active_turn_id: Option<String>,
    /// The latest turn, running or not: a question asked between turns belongs to it.
    last_turn_id: Option<String>,
    plan_mode: bool,
    interrupt_requested: bool,
    /// The events of an API error message, held until the turn shows whether it ended on that
    /// error or went on from it.
    held_api_error: Option<Vec<c::DomainEvent>>,
    /// Steers sent during the current turn, by uuid, and whether the CLI reported that their run
    /// started.
    turn_steers: HashMap<String, bool>,
    message_lifecycle: bool,
    held_turn_status: Option<TurnStatus>,
    steers_outlive_run: bool,
    /// Settles (its sender drops) once a stop receipt is read; the stopped run's result may
    /// overtake it.
    stop_receipt: Option<watch::Receiver<bool>>,
    stop_deadline: Option<StopDeadline>,
    next_deadline_id: u64,
    /// `total_cost_usd` is a running total for the current query. `None`: a resumed query whose
    /// earlier total is not known.
    query_cost_usd: Option<f64>,
    context_tokens: f64,
    pending_approvals: HashMap<String, PendingApproval>,
    pending_user_inputs: HashMap<String, PendingUserInput>,
    stream_message_id: Option<String>,
    stream_blocks: HashMap<u64, StreamBlock>,
    stream_items: HashMap<String, c::Item>,
    /// Tool calls awaiting their result, by tool_use id.
    tool_calls: HashMap<String, c::Item>,
    streamed_message_ids: HashSet<String>,
    skill_names: Option<HashSet<String>>,
    terminal_commands: Option<HashSet<String>>,
    mcp_settling: Option<u64>,
    mcp_pending: bool,
    next_settle_id: u64,
    subagents: Option<ClaudeSubagents>,
    background_tasks: Vec<Option<String>>,
    wakes: Vec<(String, f64)>,
    cron_repeats: HashMap<String, CronRepeat>,
    wake_held: bool,
    wake_timer: Option<tokio::task::JoinHandle<()>>,
    pending_wake_tools: HashMap<String, (String, Value)>,
    tasks: Vec<ClaudeTask>,
    pending_task_tools: HashMap<String, PendingTaskTool>,
    redactor: Option<Arc<ClaudeMcpRedactor>>,
}

static SESSION_COSTS: std::sync::LazyLock<Mutex<Vec<(String, f64)>>> = std::sync::LazyLock::new(Default::default);

/// The latest running total per Claude session, for this process. A query that resumes or forks
/// a session continues from the total its transcript saved, so the first result already carries
/// the earlier turns; the total a resumed query counts from lives here.
fn remember_session_cost(session_id: &str, total: f64) {
    let mut costs = SESSION_COSTS.lock().unwrap();
    costs.retain(|(id, _)| id != session_id);
    costs.push((session_id.to_owned(), total));
    let excess = costs.len().saturating_sub(SESSION_COSTS_KEPT);
    costs.drain(..excess);
}

fn session_cost(session_id: &str) -> Option<f64> {
    SESSION_COSTS.lock().unwrap().iter().find(|(id, _)| id == session_id).map(|(_, t)| *t)
}

struct Shared {
    state: Mutex<State>,
    events: mpsc::UnboundedSender<SessionEvent>,
    options: ClaudeOptions,
    env: Env,
    config_dir: PathBuf,
    /// Serializes start, restart, turn options and approval changes, as the TS promise chain.
    config_lock: tokio::sync::Mutex<()>,
    me: Weak<Shared>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn arc(&self) -> Arc<Shared> {
        self.me.upgrade().expect("Shared is alive while it runs")
    }

    fn send(&self, e: SessionEvent) {
        let _ = self.events.send(e);
    }

    fn emit(&self, e: c::DomainEvent) {
        self.send(SessionEvent::Domain(e));
    }

    fn log_raw(&self, message: String) {
        self.send(SessionEvent::Log(message));
    }

    fn redact(&self, st: &State, text: &str) -> String {
        match &st.redactor {
            Some(r) => r.redact(text),
            None => text.to_owned(),
        }
    }

    fn log(&self, st: &State, message: &str) {
        self.log_raw(self.redact(st, message));
    }

    fn new_state(&self, events: &mpsc::UnboundedSender<SessionEvent>) -> State {
        let tx = events.clone();
        let emit: Arc<dyn Fn(c::DomainEvent) + Send + Sync> = Arc::new(move |e| {
            let _ = tx.send(SessionEvent::Domain(e));
        });
        State { subagents: Some(ClaudeSubagents::new(emit)), ..State::default() }
    }

    fn with_snapshot(&self, st: &State, item: c::Item) -> c::Item {
        match &st.subagents {
            Some(s) => s.with_snapshot(item),
            None => item,
        }
    }

    // ---- turns -------------------------------------------------------------------------------

    fn start_turn(&self, st: &mut State) -> String {
        let turn_id = format!("{}-turn-{}", st.thread_id, uuid::Uuid::new_v4());
        st.active_turn_id = Some(turn_id.clone());
        st.last_turn_id = Some(turn_id.clone());
        st.interrupt_requested = false;
        st.turn_steers.clear();
        st.steers_outlive_run = false;
        st.held_turn_status = None;
        self.emit(
            serde_json::from_value(json!({
                "type": "turn.started",
                "turn": { "id": turn_id, "threadId": st.thread_id, "status": "running", "createdAt": now_ms() },
            }))
            .expect("turn.started"),
        );
        turn_id
    }

    fn emit_turn_completed(&self, turn_id: &str, status: TurnStatus) {
        self.emit(c::DomainEvent::TurnCompleted { completed_at: None, status: status.contract(), turn_id: turn_id.to_owned() });
    }

    fn assert_thread(&self, st: &State, thread_id: &str) -> api::Result<()> {
        if st.thread_id.is_empty() || thread_id != st.thread_id {
            return Err(err("unknown Claude thread"));
        }
        if st.disposed {
            return Err(err("Claude session is closed"));
        }
        Ok(())
    }

    fn require_query(&self, st: &State) -> api::Result<(Arc<dyn QueryRuntime>, u64)> {
        st.query.clone().map(|q| (q, st.query_generation)).ok_or_else(|| err("Claude Code session is not running"))
    }

    fn fail_active_turn(&self, st: &mut State, message: &str) {
        let message = self.redact(st, message);
        self.clear_stop_deadline(st, true);
        let Some(turn_id) = st.active_turn_id.clone() else {
            self.log_raw(message);
            return;
        };
        // The run ended on a held API error and the process went before its result: that error
        // is the turn's one error, as saved history shows it, not the session's end after it.
        let api_error = if st.interrupt_requested { None } else { self.take_held_api_error_text(st) };
        self.settle_held_api_error(st, false);
        if let Some(e) = &api_error {
            self.log(st, &format!("Claude Code session ended after an API error: {message}; the error: {e}"));
        }
        let shown = match &api_error {
            Some(e) => self.redact(st, &readable_api_error(e)),
            None => message.clone(),
        };
        self.emit(c::DomainEvent::ThreadError { message: shown, thread_id: st.thread_id.clone() });
        let status = if st.interrupt_requested { TurnStatus::Interrupted } else { TurnStatus::Failed };
        self.complete_streaming_items(st, c::ItemStatus::Failed, status);
        self.emit_turn_completed(&turn_id, status);
        st.active_turn_id = None;
        st.interrupt_requested = false;
        self.settle_pending(st, &message, false);
        self.clear_streaming_state(st);
        if api_error.as_deref().is_some_and(signed_out_error) {
            self.send(SessionEvent::SignedOut);
        }
    }

    fn clear_streaming_state(&self, st: &mut State) {
        st.stream_message_id = None;
        st.stream_blocks.clear();
        st.stream_items.clear();
        st.tool_calls.clear();
        st.streamed_message_ids.clear();
        st.pending_task_tools.clear();
        st.pending_wake_tools.clear();
    }

    fn complete_streaming_items(&self, st: &mut State, status: c::ItemStatus, ended: TurnStatus) {
        // The turn waited on its foreground agents; whatever still runs ends with it.
        if let Some(s) = st.subagents.as_mut() {
            s.end_turn(match ended {
                TurnStatus::Completed => c::SubagentState::Completed,
                TurnStatus::Failed => c::SubagentState::Failed,
                TurnStatus::Interrupted => c::SubagentState::Interrupted,
            });
        }
        let items: Vec<c::Item> = st.stream_items.values().cloned().collect();
        for mut item in items {
            item.text = None;
            item.status = status;
            self.emit(c::DomainEvent::ItemCompleted { item: self.with_snapshot(st, item) });
        }
        // A call whose result never came back ends with the turn, not as "running".
        let calls: Vec<c::Item> = st.tool_calls.values().cloned().collect();
        for mut call in calls {
            call.status = status;
            self.emit(c::DomainEvent::ItemCompleted { item: self.with_snapshot(st, call) });
        }
        st.stream_items.clear();
        st.tool_calls.clear();
        st.stream_blocks.clear();
    }

    // ---- held API errors ---------------------------------------------------------------------

    /// Shows a held API error message: as the turn's error when the turn ended on it and failed,
    /// as saved history reads it, else as a message. Either way in a sentence.
    fn settle_held_api_error(&self, st: &mut State, ended_on_it: bool) {
        let Some(held) = st.held_api_error.take() else { return };
        let mut signed_out = false;
        let mut out = vec![];
        for event in held {
            let c::DomainEvent::ItemCompleted { mut item } = event else {
                out.push(event);
                continue;
            };
            if item.type_ != c::ItemType::Message {
                out.push(c::DomainEvent::ItemCompleted { item });
                continue;
            }
            if let Some(text) = item.text.clone().filter(|t| !t.is_empty()) {
                self.log(st, &format!("Claude API error: {text}"));
                if signed_out_error(&text) {
                    signed_out = true;
                }
                item.text = Some(readable_api_error(&text));
            }
            if ended_on_it {
                item.type_ = c::ItemType::Error;
            }
            out.push(c::DomainEvent::ItemCompleted { item });
        }
        self.emit_domain_events(st, out);
        if signed_out {
            self.send(SessionEvent::SignedOut);
        }
    }

    /// Takes the text of a held API error message, leaving anything else it held to settle.
    fn take_held_api_error_text(&self, st: &mut State) -> Option<String> {
        let mut texts = vec![];
        let mut rest = vec![];
        for event in st.held_api_error.take().unwrap_or_default() {
            match &event {
                c::DomainEvent::ItemCompleted { item } if item.type_ == c::ItemType::Message && item.text.as_deref().is_some_and(|t| !t.is_empty()) => {
                    texts.push(item.text.clone().unwrap());
                }
                _ => rest.push(event),
            }
        }
        if texts.is_empty() {
            st.held_api_error = (!rest.is_empty()).then_some(rest);
            return None;
        }
        st.held_api_error = (!rest.is_empty()).then_some(rest);
        Some(texts.join("\n"))
    }

    fn emit_domain_events(&self, st: &mut State, events: Vec<c::DomainEvent>) {
        for event in events {
            match event {
                c::DomainEvent::ItemCompleted { item } => {
                    st.stream_items.remove(&item.id);
                    self.emit(c::DomainEvent::ItemCompleted { item: self.with_snapshot(st, item) });
                }
                c::DomainEvent::ItemStarted { item } => self.emit(c::DomainEvent::ItemStarted { item: self.with_snapshot(st, item) }),
                c::DomainEvent::UsageUpdated { usage } => {
                    let usage = match &st.reported_model {
                        Some(m) => events::with_model(usage, m),
                        None => usage,
                    };
                    self.emit(c::DomainEvent::UsageUpdated { usage });
                }
                other => self.emit(other),
            }
        }
    }

    // ---- pending requests ----------------------------------------------------------------------

    fn deny(message: &str, tool_use_id: &str) -> Value {
        json!({ "behavior": "deny", "message": message, "toolUseID": tool_use_id, "decisionClassification": "user_reject" })
    }

    /// `main_only`: only the main agent's requests; a sub-agent's outlive the turn that started it.
    fn settle_pending(&self, st: &mut State, message: &str, main_only: bool) {
        let ids: Vec<String> = st.pending_approvals.iter().filter(|(_, p)| !main_only || p.agent_id.is_none()).map(|(k, _)| k.clone()).collect();
        for id in ids {
            if let Some(p) = st.pending_approvals.remove(&id) {
                let _ = p.respond.send(Self::deny(message, &p.tool_use_id));
                self.emit(c::DomainEvent::ApprovalResolved { id });
            }
        }
        let ids: Vec<String> = st.pending_user_inputs.iter().filter(|(_, p)| !main_only || p.agent_id.is_none()).map(|(k, _)| k.clone()).collect();
        for id in ids {
            if let Some(p) = st.pending_user_inputs.remove(&id) {
                let _ = p.respond.send(Self::deny(message, &p.tool_use_id));
                self.emit(c::DomainEvent::UserInputResolved { id });
            }
        }
    }

    /// Clients drop a chat's open requests when a turn ends (approvals) or fails (both), and a
    /// Stop settles them for the user; a sub-agent's request stays open, so it is closed and asked
    /// again under the same id. Questions survive a completed turn in every client, so they are
    /// sent again only after a failed or stopped one.
    fn reannounce_agent_requests(&self, st: &State, status: TurnStatus) {
        for (id, p) in &st.pending_approvals {
            if p.agent_id.is_none() {
                continue;
            }
            self.emit(c::DomainEvent::ApprovalResolved { id: id.clone() });
            if let Ok(request) = serde_json::from_value(p.request.clone()) {
                self.emit(c::DomainEvent::ApprovalRequested { request });
            }
        }
        if status == TurnStatus::Completed {
            return;
        }
        for (id, p) in &st.pending_user_inputs {
            if p.agent_id.is_none() {
                continue;
            }
            self.emit(c::DomainEvent::UserInputResolved { id: id.clone() });
            if let Ok(request) = serde_json::from_value(p.request.clone()) {
                self.emit(c::DomainEvent::UserInputRequested { request });
            }
        }
    }

    // ---- stop deadline -------------------------------------------------------------------------

    /// Starts the wait for the stopped run's result. The returned receiver turns true once the
    /// stop is over: the run reported, the turn ended, or the deadline ended it. A second Stop
    /// keeps the first deadline.
    fn await_stopped_run(&self, st: &mut State, turn_id: &str) -> watch::Receiver<bool> {
        let generation = st.query_generation;
        if let Some(cur) = &st.stop_deadline
            && cur.generation == generation && cur.turn_id == turn_id {
                return cur.ended.subscribe();
            }
        self.clear_stop_deadline(st, true);
        let (ended, rx) = watch::channel(false);
        st.next_deadline_id += 1;
        let id = st.next_deadline_id;
        let me = self.arc();
        let turn = turn_id.to_owned();
        let timeout = self.options.stop_timeout;
        let task = tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let mut st = me.lock();
            let Some(d) = st.stop_deadline.take_if(|d| d.id == id) else { return };
            me.abandon_stopped_turn(&mut st, generation, &turn);
            let _ = d.ended.send(true);
        });
        st.stop_deadline = Some(StopDeadline { id, generation, turn_id: turn_id.to_owned(), ended, task, asking: 0, accepted: false });
        rx
    }

    /// `over`: the stopped run reported or the turn ended, so a Stop still waiting for Claude's
    /// answer is done. Otherwise only the deadline goes, and that answer still decides.
    fn clear_stop_deadline(&self, st: &mut State, over: bool) {
        let Some(d) = st.stop_deadline.take() else { return };
        d.task.abort();
        if over {
            let _ = d.ended.send(true);
        }
    }

    /// Claude neither ended the stopped run nor, possibly, answered the Stop: the CLI hung or lost
    /// the request. End the turn as stopped and the process with it; the owner starts a new
    /// process for the next prompt, which resumes the session.
    fn abandon_stopped_turn(&self, st: &mut State, generation: u64, turn_id: &str) {
        if st.disposed || st.query_generation != generation || st.active_turn_id.as_deref() != Some(turn_id) {
            return;
        }
        self.log(st, &format!("Claude did not end the stopped turn within {}; ending its process", describe_duration(self.options.stop_timeout)));
        self.settle_held_api_error(st, false);
        self.complete_streaming_items(st, c::ItemStatus::Failed, TurnStatus::Interrupted);
        self.emit_turn_completed(turn_id, TurnStatus::Interrupted);
        st.active_turn_id = None;
        st.interrupt_requested = false;
        st.turn_steers.clear();
        st.held_turn_status = None;
        st.steers_outlive_run = false;
        st.stop_receipt = None;
        self.clear_streaming_state(st);
        // A new generation keeps the closed query's late messages and its end from reporting.
        st.query_generation += 1;
        self.stop_mcp_settle(st);
        if let Some(q) = st.query.take() {
            q.close();
        }
        if let Some(s) = st.subagents.as_mut() {
            s.end_session();
        }
        self.end_background_work(st);
        self.settle_pending(st, "Claude turn was stopped.", false);
        self.send(SessionEvent::Disconnected);
    }

    // ---- background work -----------------------------------------------------------------------

    fn has_background_work(st: &State) -> bool {
        !st.background_tasks.is_empty() || st.wake_held
    }

    fn change_background_work(&self, st: &mut State, change: impl FnOnce(&mut State)) {
        let before = Self::has_background_work(st);
        change(st);
        if Self::has_background_work(st) != before {
            self.send(SessionEvent::BackgroundWorkChanged);
        }
    }

    /// The process ended, and with it its background work and the wake-ups it scheduled.
    fn end_background_work(&self, st: &mut State) {
        let lost: Vec<String> = st.background_tasks.iter().flatten().cloned().collect();
        self.change_background_work(st, |st| {
            st.background_tasks.clear();
            st.wakes.clear();
            st.cron_repeats.clear();
            if let Some(t) = st.wake_timer.take() {
                t.abort();
            }
            st.wake_held = false;
        });
        if !lost.is_empty() {
            self.send(SessionEvent::BackgroundTasksLost(lost));
        }
    }

    /// A wake-up due within the hour holds the process: ending it would end the loop without a
    /// word. One timer moves the hold: it starts once the next wake-up is that near and ends
    /// `WAKE_GRACE_MS` past its time, unless the run it started scheduled another.
    fn hold_for_wakes(&self, st: &mut State) {
        if let Some(t) = st.wake_timer.take() {
            t.abort();
        }
        let now = now_ms();
        let mut next: Option<f64> = None;
        let mut i = 0;
        while i < st.wakes.len() {
            let (key, at) = st.wakes[i].clone();
            let mut due = at;
            if at + tasks::WAKE_GRACE_MS <= now {
                // Past: a recurring task is due again at its next match, until it expires.
                let again = st.cron_repeats.get(&key).and_then(|r| crate::cron::next_cron_fire(&r.matches, at.max(now - tasks::WAKE_GRACE_MS), r.until, r.offset));
                match again {
                    None => {
                        st.wakes.remove(i);
                        st.cron_repeats.remove(&key);
                        continue;
                    }
                    Some(d) => {
                        due = d;
                        st.wakes[i].1 = d;
                    }
                }
            }
            next = Some(next.map_or(due, |n: f64| n.min(due)));
            i += 1;
        }
        let held = next.is_some_and(|n| n - now <= tasks::WAKE_HOLD_MS);
        if let Some(n) = next {
            let change_at = if held { n + tasks::WAKE_GRACE_MS } else { n - tasks::WAKE_HOLD_MS };
            // A one-shot task can be months away, past what a timer should wait: look again daily.
            let wait = Duration::from_millis((change_at - now).clamp(0.0, tasks::DAY_MS) as u64);
            let me = self.arc();
            let generation = st.query_generation;
            st.wake_timer = Some(tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                let mut st = me.lock();
                if st.query_generation == generation {
                    me.hold_for_wakes(&mut st);
                }
            }));
        }
        self.change_background_work(st, |st| st.wake_held = held);
    }

    fn apply_wake_result(&self, st: &mut State, event: &Value) {
        if st.pending_wake_tools.is_empty() {
            return;
        }
        let Some(content) = event.pointer("/message/content").and_then(Value::as_array) else { return };
        let mut results = content.iter().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
        let Some(block) = results.next().filter(|_| results.next().is_none()) else { return };
        let Some(id) = block.get("tool_use_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
        let Some((name, input)) = st.pending_wake_tools.remove(id) else { return };
        if block.get("is_error").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let changes = tasks::claude_wake_changes(&name, Some(&input), event.get("tool_use_result"), now_ms());
        if changes.is_empty() {
            return;
        }
        for ch in changes {
            st.wakes.retain(|(k, _)| *k != ch.key);
            st.cron_repeats.remove(&ch.key);
            let Some(at) = ch.at else { continue };
            st.wakes.push((ch.key.clone(), at));
            if let Some(r) = ch.repeat {
                st.cron_repeats.insert(ch.key, r);
            }
        }
        // A chat that schedules many keeps the newest few.
        while st.wakes.len() > MAX_WAKES {
            let (k, _) = st.wakes.remove(0);
            st.cron_repeats.remove(&k);
        }
        self.hold_for_wakes(st);
    }

    // ---- MCP settle ----------------------------------------------------------------------------

    /// Claude starts plugin, connector and settings servers after init without telling the
    /// stream, so the first status list shows them pending. Poll until none is (at most 30 s),
    /// then announce one change.
    fn settle_mcp(&self, st: &mut State, query: Arc<dyn QueryRuntime>, generation: u64) {
        self.stop_mcp_settle(st);
        st.next_settle_id += 1;
        let settle = st.next_settle_id;
        st.mcp_settling = Some(settle);
        let me = self.arc();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + MCP_SETTLE;
            loop {
                tokio::time::sleep(MCP_SETTLE_POLL).await;
                let live = |st: &State| st.mcp_settling == Some(settle) && st.query_generation == generation && !st.disposed;
                if !live(&me.lock()) {
                    return;
                }
                // A query that cannot answer has nothing left to settle.
                let pending = match query.mcp_server_status().await {
                    Ok(s) => s.iter().any(|s| s.get("status").and_then(Value::as_str) == Some("pending")),
                    Err(_) => false,
                };
                let mut st = me.lock();
                if !live(&st) {
                    return;
                }
                st.mcp_pending = pending;
                if pending && tokio::time::Instant::now() < deadline {
                    continue;
                }
                st.mcp_settling = None;
                me.send(SessionEvent::McpChanged);
                return;
            }
        });
    }

    fn stop_mcp_settle(&self, st: &mut State) {
        st.mcp_settling = None;
        st.mcp_pending = false;
    }

    // ---- message handling ----------------------------------------------------------------------

    fn on_message(&self, st: &mut State, message: Value) {
        if let Some(id) = message.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())
            && st.session_id.as_deref() != Some(id) {
                st.session_id = Some(id.to_owned());
            }
        let kind = message.get("type").and_then(Value::as_str).unwrap_or_default();
        let subtype = message.get("subtype").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "command_lifecycle" => self.on_command_lifecycle(st, &message),
            "stream_event" => self.on_stream_event(st, &message),
            "assistant" => self.on_assistant(st, message),
            "user" => self.on_user(st, message),
            "result" => self.on_result(st, &message),
            "rate_limit_event" => {
                let info = message.get("rate_limit_info").cloned().unwrap_or(Value::Null);
                if let Some(u) = info.get("utilization").and_then(Value::as_f64).filter(|u| *u > 0.9) {
                    self.log_raw(format!("rate limit at {}%", (u * 100.0).round()));
                }
                // The event carries the windows' values, so nothing has to be read again.
                let rows = map_claude_rate_limit_event(&info);
                if !rows.is_empty() {
                    self.send(SessionEvent::LimitsUpdated(rows));
                }
            }
            "auth_status" => {
                if let Some(e) = message.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                    self.log(st, &format!("Claude authentication: {e}"));
                }
            }
            "system" => self.on_system(st, &message, subtype),
            _ => {}
        }
    }

    fn on_system(&self, st: &mut State, message: &Value, subtype: &str) {
        if subtype == "commands_changed" {
            // The runtime keeps its command list current with this push.
            self.send(SessionEvent::CommandsChanged);
            return;
        }
        if st.subagents.as_mut().is_some_and(|s| s.on_task_message(message)) {
            return;
        }
        match subtype {
            "background_tasks_changed" => {
                // Every live background task after a start, end or kill, with replace semantics.
                // When one ends, the CLI reports it in a turn of its own. Ambient tasks are
                // housekeeping and never activity.
                let labels: Vec<Option<String>> = message
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map(|tasks| {
                        tasks
                            .iter()
                            .filter(|t| t.is_object() && t.get("ambient").and_then(Value::as_bool) != Some(true))
                            .map(|t| {
                                let description = t.get("description").and_then(Value::as_str);
                                let id = t.get("task_id").and_then(Value::as_str);
                                // An unnamed task still holds the runtime, but has no label.
                                if description.is_none() && id.is_none() {
                                    return None;
                                }
                                let label = description.map(str::trim).filter(|s| !s.is_empty()).or(id.map(str::trim).filter(|s| !s.is_empty())).unwrap_or("a background task");
                                Some(self.redact(st, label))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.change_background_work(st, |st| st.background_tasks = labels);
            }
            "init" => {
                st.reported_model = message.get("model").and_then(Value::as_str).map(String::from);
                st.message_lifecycle = message.get("capabilities").and_then(Value::as_array).is_some_and(|c| c.iter().any(|v| v.as_str() == Some("msg_lifecycle_v1")));
                self.on_command_hints(st, message.get("skills"), message.get("terminal_slash_commands"));
                if let Some(v) = message.get("claude_code_version").and_then(Value::as_str).filter(|v| !v.starts_with(SUPPORTED)) {
                    self.log_raw(format!("claude-code {v} is newer than the {SUPPORTED}.x compatibility baseline"));
                }
            }
            _ => {}
        }
    }

    /// system/init says which commands are skills and which only work in a terminal.
    fn on_command_hints(&self, st: &mut State, skills: Option<&Value>, terminal: Option<&Value>) {
        let names = |v: Option<&Value>| v.and_then(Value::as_array).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect::<HashSet<_>>());
        let (next_skills, next_terminal) = (names(skills), names(terminal));
        if next_skills == st.skill_names && next_terminal.as_ref().or(st.terminal_commands.as_ref()) == st.terminal_commands.as_ref() {
            return;
        }
        st.skill_names = next_skills;
        // Claude leaves the field out when no command carries the tag and on older CLIs; the
        // list known so far then stays.
        if next_terminal.is_some() {
            st.terminal_commands = next_terminal;
        }
        self.send(SessionEvent::CommandsChanged);
    }

    fn on_command_lifecycle(&self, st: &mut State, message: &Value) {
        let (Some(turn_id), Some(uuid), Some(state)) =
            (st.active_turn_id.clone(), message.get("command_uuid").and_then(Value::as_str), message.get("state").and_then(Value::as_str))
        else {
            return;
        };
        if !st.turn_steers.contains_key(uuid) {
            return;
        }
        if state == "started" {
            st.turn_steers.insert(uuid.to_owned(), true);
            st.held_turn_status = None;
            return;
        }
        if state != "completed" && state != "cancelled" {
            return;
        }
        st.turn_steers.remove(uuid);
        // A held turn is between runs. A steer that ends without a run of its own may leave it
        // nothing more to wait for.
        let Some(status) = st.held_turn_status else { return };
        if st.turn_steers.values().any(|started| !started) {
            return;
        }
        st.held_turn_status = None;
        self.clear_stop_deadline(st, true);
        self.settle_held_api_error(st, status == TurnStatus::Failed);
        self.emit_turn_completed(&turn_id, status);
        st.active_turn_id = None;
        self.reannounce_agent_requests(st, status);
    }

    fn on_assistant(&self, st: &mut State, message: Value) {
        // Subagent (Task) snapshots belong to the sidechain. Saved history leaves them out, so
        // the live transcript must too, and they must not touch the main plan or model label.
        if message.get("parent_tool_use_id").is_some_and(|v| !v.is_null() && v != "") {
            if let Some(s) = st.subagents.as_mut() {
                s.on_child_message(&message);
            }
            return;
        }
        let error = message.get("error").filter(|e| !e.is_null() && *e != "");
        if let Some(e) = error {
            self.log(st, &format!("Claude assistant error: {}", e.as_str().map_or_else(|| e.to_string(), String::from)));
        }
        // Output that no turn waits for, such as a steer that outlived its turn, gets its own.
        let turn_id = match st.active_turn_id.clone() {
            Some(t) => t,
            None => self.start_turn(st),
        };
        let content = message.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
        for block in &content {
            if block.get("type").and_then(Value::as_str) == Some("tool_use")
                && let (Some(id), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str)) {
                    let empty = Map::new();
                    let input = block.get("input").and_then(Value::as_object).unwrap_or(&empty);
                    if let Some(s) = st.subagents.as_mut() {
                        s.spawn(id, name, input);
                    }
                }
        }
        if let Some(model) = message.pointer("/message/model").and_then(Value::as_str).filter(|m| *m != SYNTHETIC_MODEL) {
            st.reported_model = Some(model.to_owned());
        } else if message.pointer("/message/model").is_none() {
            st.reported_model = None;
        }
        let used = events::context_tokens(message.pointer("/message/usage"));
        if used > 0.0 {
            st.context_tokens = used;
        }
        let streamed = message.pointer("/message/id").and_then(Value::as_str).is_some_and(|id| st.streamed_message_ids.contains(id));
        let filtered;
        let event = if streamed {
            let mut m = message.clone();
            if let Some(Value::Array(blocks)) = m.pointer_mut("/message/content") {
                blocks.retain(|b| !matches!(b.get("type").and_then(Value::as_str), Some("text" | "thinking")));
            }
            filtered = m;
            &filtered
        } else {
            &message
        };
        let events = to_domain_events(event, &turn_id, Some(&mut st.tool_calls));
        // Claude Code puts a request the API refused into a made-up assistant message that names
        // the error. Its run then ends on it. Until the turn ends, it may still go on: a steer's
        // run, or a result that says the run succeeded after all. Text that a Stop caused is not
        // held.
        if error.is_some() && !st.interrupt_requested {
            st.held_api_error.get_or_insert_with(Vec::new).extend(events);
        } else {
            self.settle_held_api_error(st, false);
            self.emit_domain_events(st, events);
        }
        tasks::note_claude_task_tools(&mut st.pending_task_tools, &message);
        for block in &content {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let (Some(id), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str)) else { continue };
            if tasks::WAKE_TOOLS.contains(&name) {
                st.pending_wake_tools.insert(id.to_owned(), (name.to_owned(), block.get("input").cloned().unwrap_or(Value::Null)));
            }
            if name == "TodoWrite"
                && let Some(steps) = block.get("input").and_then(tasks::todo_steps).filter(|s| !s.is_empty())
                    && let Some(t) = &st.active_turn_id {
                        self.emit_plan_updated(t, steps);
                    }
        }
    }

    fn emit_plan_updated(&self, turn_id: &str, steps: Vec<Value>) {
        if let Ok(e) = serde_json::from_value(json!({ "type": "plan.updated", "turnId": turn_id, "steps": steps })) {
            self.emit(e);
        }
    }

    fn on_user(&self, st: &mut State, message: Value) {
        if message.get("parent_tool_use_id").is_some_and(|v| !v.is_null() && v != "") {
            if let Some(s) = st.subagents.as_mut() {
                s.on_child_message(&message);
            }
            return;
        }
        let Some(turn_id) = st.active_turn_id.clone() else { return };
        let events = to_domain_events(&message, &turn_id, Some(&mut st.tool_calls));
        self.emit_domain_events(st, events);
        // Task results.
        if let Some(next) = tasks::apply_claude_task_result(&st.tasks, &mut st.pending_task_tools, &message) {
            st.tasks = next;
            self.emit_plan_updated(&turn_id, tasks::claude_plan_steps(&st.tasks));
        }
        self.apply_wake_result(st, &message);
    }

    fn on_result(&self, st: &mut State, message: &Value) {
        // A stopped run ended: Claude handled the Stop, even when steers run on in the turn.
        self.clear_stop_deadline(st, true);
        let Some(turn_id) = st.active_turn_id.clone() else { return };
        st.resume_on_restart = true;
        // Usage tokens are per turn, but the cost is the query's running total: report only this
        // turn's share so the store can sum turns. A drop means the CLI started over. A zeroed
        // total says nothing about the running total. Where this turn's share is unknown, the
        // cost is left out rather than reported as $0.
        let total = message.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
        let cost = match st.query_cost_usd {
            Some(base) if total > 0.0 => Some(if total < base { total } else { total - base }),
            _ => None,
        };
        if total > 0.0 {
            st.query_cost_usd = Some(total);
            if let Some(id) = &st.session_id {
                remember_session_cost(id, total);
            }
        }
        if let Some(usage) = events::to_usage(message.get("usage"), cost) {
            let usage = match &st.reported_model {
                Some(m) => events::with_model(usage, m),
                None => usage,
            };
            self.emit(c::DomainEvent::UsageUpdated { usage });
        }
        // Last, so the latest usage a client replays is the context reading.
        if let Some(window) = events::model_context_window(message.get("modelUsage"), st.reported_model.as_deref())
            && st.context_tokens > 0.0 {
                self.emit(c::DomainEvent::UsageUpdated { usage: events::context_usage(st.context_tokens, window, st.reported_model.as_deref()) });
            }
        // Claude Code puts an "[ede_diagnostic]" line first in the errors of a run that ended
        // without an answer: Stop, a run cut short, or a reply that never came. It is its own
        // telemetry, which its own clients never show.
        let errors: Vec<String> = message.get("errors").and_then(Value::as_array).map(|a| a.iter().filter_map(|e| e.as_str().map(String::from)).collect()).unwrap_or_default();
        let shown: Vec<&String> = errors.iter().filter(|e| !e.starts_with("[ede_diagnostic]")).collect();
        let is_error = message.get("is_error").and_then(Value::as_bool) == Some(true);
        let reason = message.get("terminal_reason").and_then(Value::as_str);
        let cut_short = is_error && !errors.is_empty() && shown.is_empty() && matches!(reason, Some("aborted_streaming" | "aborted_tools"));
        if is_error && !errors.is_empty() {
            let text = self.redact(st, &errors.join("\n"));
            if st.interrupt_requested {
                self.log_raw(format!("Claude stopped turn: {text}"));
            } else if shown.is_empty() {
                self.log_raw(format!("Claude ended the turn ({}): {text}", reason.unwrap_or("no reason")));
                if !cut_short {
                    self.emit(c::DomainEvent::ThreadError { message: "Claude Code ended the turn without an answer.".into(), thread_id: st.thread_id.clone() });
                }
            } else {
                let joined = shown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n");
                self.emit(c::DomainEvent::ThreadError { message: self.redact(st, &joined), thread_id: st.thread_id.clone() });
                if shown.iter().any(|e| signed_out_error(e)) {
                    self.send(SessionEvent::SignedOut);
                }
            }
        }
        let status = if st.interrupt_requested || cut_short {
            TurnStatus::Interrupted
        } else if is_error {
            TurnStatus::Failed
        } else {
            TurnStatus::Completed
        };
        self.complete_streaming_items(st, if status == TurnStatus::Completed { c::ItemStatus::Completed } else { c::ItemStatus::Failed }, status);
        // A steer cuts the run it steers short, and the CLI starts it as a run of its own, Stop or
        // not. Until every steer has started, a result ends only one run of the turn.
        let steer_waits = st.message_lifecycle && st.turn_steers.values().any(|started| !started);
        // A held API error is the turn's error once a run failed on it and nothing carries the
        // turn on; a steer's run may still, and a run that did not fail went on from it.
        let steered = steer_waits || st.steers_outlive_run;
        if !steered || status != TurnStatus::Failed {
            self.settle_held_api_error(st, status == TurnStatus::Failed);
        }
        // Only the stopped run ended. The steers it left queued run next, and their answer and
        // result belong to the turn they steered, not to whichever prompt comes after.
        if steer_waits || st.steers_outlive_run {
            // Without lifecycle reports the next result is the steers' own.
            if steer_waits {
                st.held_turn_status = Some(status);
            } else {
                st.turn_steers.clear();
            }
            st.steers_outlive_run = false;
        } else {
            self.emit_turn_completed(&turn_id, status);
            st.active_turn_id = None;
        }
        st.interrupt_requested = false;
        // A background agent runs on after the turn that started it, and so do its requests.
        self.settle_pending(st, "Claude turn ended before the request was answered.", true);
        self.reannounce_agent_requests(st, status);
        self.clear_streaming_state(st);
    }

    /// Every streamed delta passes here: a delta costs a few lookups and three small strings.
    fn on_stream_event(&self, st: &mut State, message: &Value) {
        if message.get("parent_tool_use_id").is_some_and(|v| !v.is_null() && v != "") {
            return;
        }
        let Some(event) = message.get("event") else { return };
        let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
        // The hot path: no allocation beyond the delta's own strings.
        if kind == "content_block_delta" {
            let Some(turn_id) = st.active_turn_id.as_deref() else { return };
            let Some(index) = event.get("index").and_then(Value::as_u64) else { return };
            let delta = event.get("delta");
            let text = match delta.and_then(|d| d.get("type")).and_then(Value::as_str) {
                Some("text_delta") => delta.and_then(|d| d.get("text")).and_then(Value::as_str),
                Some("thinking_delta") => delta.and_then(|d| d.get("thinking")).and_then(Value::as_str),
                _ => None,
            };
            let (Some(text), Some(block)) = (text.filter(|t| !t.is_empty()), st.stream_blocks.get_mut(&index)) else { return };
            block.text.push_str(text);
            self.emit(c::DomainEvent::ItemDelta { item_id: block.id.clone(), text_delta: text.to_owned(), turn_id: turn_id.to_owned() });
            return;
        }
        let turn_id = match st.active_turn_id.clone() {
            Some(t) => t,
            None if kind == "message_start" || kind == "content_block_start" => self.start_turn(st),
            None => return,
        };
        match kind {
            "message_start" => {
                st.stream_message_id = event.pointer("/message/id").and_then(Value::as_str).map(String::from);
                // The turn goes on after an API error: it shows before the answer that follows it.
                self.settle_held_api_error(st, false);
            }
            "content_block_start" => {
                let Some(index) = event.get("index").and_then(Value::as_u64) else { return };
                let Some(raw) = event.get("content_block") else { return };
                match raw.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        let (Some(raw_id), Some(name)) = (raw.get("id").and_then(Value::as_str), raw.get("name").and_then(Value::as_str)) else { return };
                        let empty = Map::new();
                        let input = raw.get("input").and_then(Value::as_object).unwrap_or(&empty);
                        let id = format!("{raw_id}-call");
                        let mut item = new_item(id.clone(), &turn_id, c::ItemType::ToolCall, c::ItemStatus::Started, now_ms());
                        events::tool_use_item_fields(name, input).apply(&mut item);
                        if let Some(s) = st.subagents.as_mut() {
                            s.spawn(raw_id, name, input);
                        }
                        st.stream_items.insert(id, item.clone());
                        self.emit(c::DomainEvent::ItemStarted { item: self.with_snapshot(st, item) });
                    }
                    Some(kind @ ("text" | "thinking")) => {
                        let message_id = st.stream_message_id.clone().or_else(|| message.get("uuid").and_then(Value::as_str).map(String::from)).unwrap_or_default();
                        let text = raw.get(if kind == "text" { "text" } else { "thinking" }).and_then(Value::as_str).unwrap_or_default();
                        let block = StreamBlock {
                            id: format!("{message_id}-{kind}-{index}"),
                            turn_id: turn_id.clone(),
                            message: kind == "text",
                            text: text.to_owned(),
                            created_at: now_ms(),
                        };
                        st.streamed_message_ids.insert(message_id);
                        let mut item = new_item(block.id.clone(), &turn_id, if block.message { c::ItemType::Message } else { c::ItemType::Reasoning }, c::ItemStatus::Started, block.created_at);
                        if block.message {
                            item.role = Some(c::ItemRole::Assistant);
                        }
                        item.text = Some(String::new());
                        st.stream_items.insert(item.id.clone(), item.clone());
                        self.emit(c::DomainEvent::ItemStarted { item });
                        if !text.is_empty() {
                            self.emit(c::DomainEvent::ItemDelta { item_id: block.id.clone(), text_delta: text.to_owned(), turn_id });
                        }
                        st.stream_blocks.insert(index, block);
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let Some(index) = event.get("index").and_then(Value::as_u64) else { return };
                let Some(block) = st.stream_blocks.remove(&index) else { return };
                st.stream_items.remove(&block.id);
                let mut item = new_item(block.id, &block.turn_id, if block.message { c::ItemType::Message } else { c::ItemType::Reasoning }, c::ItemStatus::Completed, block.created_at);
                if block.message {
                    item.role = Some(c::ItemRole::Assistant);
                }
                item.text = Some(block.text);
                self.emit(c::DomainEvent::ItemCompleted { item });
            }
            _ => {}
        }
    }

    /// The plan as ExitPlanMode's permission request carries it. The call's own input in the
    /// stream can come without it, so the plan item takes its words from here.
    fn hand_plan_over(&self, st: &mut State, tool_use_id: &str, plan: Option<&str>) {
        let Some(plan) = plan.filter(|p| !p.trim().is_empty()) else { return };
        let call = st.tool_calls.get(tool_use_id).cloned();
        let Some(turn_id) = call.as_ref().map(|c| c.turn_id.clone()).or_else(|| st.active_turn_id.clone()) else { return };
        let mut item = call.clone().unwrap_or_else(|| new_item(format!("{tool_use_id}-call"), &turn_id, c::ItemType::Plan, c::ItemStatus::Started, now_ms()));
        item.type_ = c::ItemType::Plan;
        item.status = c::ItemStatus::Started;
        item.text = Some(plan.to_owned());
        if call.is_some() {
            st.tool_calls.insert(tool_use_id.to_owned(), item.clone());
        }
        self.emit(c::DomainEvent::ItemCompleted { item });
    }
}

// ---------------------------------------------------------------------------------------------
// Permissions (the `canUseTool` callback)

fn approval_request(id: &str, tool: &str, input: &Value, req: &ToolPermissionRequest) -> Value {
    let cwd = input.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
    let kind = if SHELL_TOOLS.contains(&tool) {
        "command"
    } else if events::EDIT_TOOLS.contains(&tool) && tool != "MultiEdit" {
        "file_change"
    } else {
        "permissions"
    };
    let path = req
        .blocked_path
        .clone()
        .or_else(|| input.get("file_path").filter(|v| !v.is_null()).or_else(|| input.get("path")).filter(|v| !v.is_null()).map(|v| v.as_str().map_or_else(|| v.to_string(), String::from)))
        .filter(|p| !p.is_empty());
    let explanation = req.title.clone().or_else(|| req.description.clone()).or_else(|| req.decision_reason.clone());
    let reason = if kind == "permissions" {
        let text = [Some(tool.to_owned()), explanation.clone(), Some(input.to_string())].into_iter().flatten().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
        Some(text.chars().take(2000).collect::<String>())
    } else {
        explanation
    };
    let mut v = json!({ "id": id, "kind": kind, "createdAt": now_ms() });
    if let Some(r) = reason.filter(|r| !r.is_empty()) {
        v["reason"] = r.into();
    }
    if kind == "command" {
        v["command"] = events::tool_use_item_fields(tool, input.as_object().unwrap_or(&Map::new())).command_text().into();
    }
    if let Some(cwd) = cwd {
        v["cwd"] = cwd.into();
    }
    if let Some(p) = path {
        v["path"] = p.into();
    }
    v
}

trait CommandText {
    fn command_text(self) -> String;
}

impl CommandText for events::ToolFields {
    fn command_text(self) -> String {
        match self {
            Self::Command { command } => command,
            _ => String::new(),
        }
    }
}

fn parse_user_input_questions(input: &Value) -> Vec<Value> {
    let Some(questions) = input.get("questions").and_then(Value::as_array) else { return vec![] };
    let text = |v: Option<&Value>| v.map(|v| v.as_str().map_or_else(|| v.to_string(), String::from));
    let mut out = vec![];
    for (index, raw) in questions.iter().enumerate() {
        let Some(question) = text(raw.get("question")).map(|q| q.trim().to_owned()).filter(|q| !q.is_empty()) else { continue };
        let options: Vec<Value> = raw
            .get("options")
            .and_then(Value::as_array)
            .map(|opts| {
                opts.iter()
                    .filter_map(|o| {
                        let label = text(o.get("label"))?.trim().to_owned();
                        if label.is_empty() {
                            return None;
                        }
                        let description = text(o.get("description")).map(|d| d.trim().to_owned()).filter(|d| !d.is_empty()).unwrap_or_else(|| format!("Choose {label}"));
                        Some(json!({ "label": label, "description": description }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let header = text(raw.get("header")).map(|h| h.trim().to_owned()).filter(|h| !h.is_empty()).unwrap_or_else(|| format!("Question {}", index + 1));
        let mut q = json!({
            // Claude Code uses the full question text as the answer-map key.
            "id": question, "header": header, "question": question, "allowOther": true, "secret": false,
            "options": if options.is_empty() { Value::Null } else { Value::Array(options) },
        });
        if raw.get("multiSelect").and_then(Value::as_bool) == Some(true) {
            q["multiSelect"] = true.into();
        }
        out.push(q);
    }
    out
}

struct Permissions {
    shared: Weak<Shared>,
}

#[async_trait]
impl PermissionHandler for Permissions {
    async fn can_use_tool(&self, req: ToolPermissionRequest, cancel: CancellationToken) -> Result<Option<Value>, String> {
        let Some(shared) = self.shared.upgrade() else { return Err("Claude session is closed".into()) };
        let input = if req.input.is_object() { req.input.clone() } else { json!({}) };
        let tool_use_id = req.tool_use_id.clone();
        let rx = {
            let mut st = shared.lock();
            if req.tool_name == "AskUserQuestion" {
                match shared.request_user_input(&mut st, &input, &req) {
                    Ok(rx) => rx,
                    Err(denied) => return Ok(Some(denied)),
                }
            } else {
                // A plan turn hands its plan over here, and the call already shows it (a `plan`
                // item). Allowing it would leave plan mode and build at once; the user decides.
                if req.tool_name == PLAN_TOOL && st.plan_mode && req.agent_id.is_none() {
                    shared.hand_plan_over(&mut st, &tool_use_id, input.get("plan").and_then(Value::as_str));
                    return Ok(Some(json!({ "behavior": "deny", "message": PLAN_HANDED_OVER, "toolUseID": tool_use_id })));
                }
                if st.settings.approval.unwrap_or(c::ApprovalMode::Ask) == c::ApprovalMode::Full {
                    return Ok(Some(json!({ "behavior": "allow", "updatedInput": input, "toolUseID": tool_use_id })));
                }
                // No turn needs to run: a background agent asks after the turn that started it ended.
                let id = uuid::Uuid::new_v4().to_string();
                let request = approval_request(&id, &req.tool_name, &input, &req);
                let (tx, rx) = oneshot::channel();
                st.pending_approvals.insert(
                    id.clone(),
                    PendingApproval {
                        respond: tx,
                        input: input.clone(),
                        suggestions: req.suggestions.clone().unwrap_or_default(),
                        tool_use_id: tool_use_id.clone(),
                        request: request.clone(),
                        agent_id: req.agent_id.clone(),
                    },
                );
                if let Ok(request) = serde_json::from_value(request) {
                    shared.emit(c::DomainEvent::ApprovalRequested { request });
                }
                let _ = id;
                rx
            }
        };
        tokio::select! {
            answer = rx => Ok(Some(answer.unwrap_or_else(|_| Shared::deny("Claude session closed.", &tool_use_id)))),
            _ = cancel.cancelled() => {
                let mut st = shared.lock();
                let message = if req.tool_name == "AskUserQuestion" { "User question was cancelled." } else { "Tool request was cancelled." };
                // Whichever map holds it settles it; the answer goes nowhere (the CLI withdrew).
                let ids: Vec<String> = st.pending_approvals.iter().filter(|(_, p)| p.tool_use_id == tool_use_id).map(|(k, _)| k.clone()).collect();
                for id in ids {
                    if let Some(p) = st.pending_approvals.remove(&id) {
                        let _ = p.respond.send(Shared::deny(message, &tool_use_id));
                        shared.emit(c::DomainEvent::ApprovalResolved { id });
                    }
                }
                let ids: Vec<String> = st.pending_user_inputs.iter().filter(|(_, p)| p.tool_use_id == tool_use_id).map(|(k, _)| k.clone()).collect();
                for id in ids {
                    if let Some(p) = st.pending_user_inputs.remove(&id) {
                        let _ = p.respond.send(Shared::deny(message, &tool_use_id));
                        shared.emit(c::DomainEvent::UserInputResolved { id });
                    }
                }
                Ok(Some(Shared::deny(message, &tool_use_id)))
            }
        }
    }
}

impl Shared {
    /// `Err` carries the permission result that refuses the question.
    fn request_user_input(&self, st: &mut State, input: &Value, req: &ToolPermissionRequest) -> Result<oneshot::Receiver<Value>, Value> {
        // Asked between turns, by a background agent, it belongs to the turn that started the agent.
        let Some(turn_id) = st.active_turn_id.clone().or_else(|| st.last_turn_id.clone()) else {
            return Err(json!({ "behavior": "deny", "message": "Claude turn is no longer active.", "toolUseID": req.tool_use_id }));
        };
        let questions = parse_user_input_questions(input);
        if questions.is_empty() {
            return Err(json!({ "behavior": "deny", "message": "Claude asked an invalid empty question.", "toolUseID": req.tool_use_id }));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let request = json!({ "id": id, "turnId": turn_id, "questions": questions, "autoResolutionMs": null, "createdAt": now_ms() });
        let (tx, rx) = oneshot::channel();
        st.pending_user_inputs.insert(
            id,
            PendingUserInput { respond: tx, input: input.clone(), tool_use_id: req.tool_use_id.clone(), request: request.clone(), agent_id: req.agent_id.clone() },
        );
        if let Ok(request) = serde_json::from_value(request) {
            self.emit(c::DomainEvent::UserInputRequested { request });
        }
        Ok(rx)
    }
}

// ---------------------------------------------------------------------------------------------
// Query lifecycle

impl Shared {
    fn query_options(&self, st: &State, settings: &SessionSettings, redactor: &Arc<ClaudeMcpRedactor>) -> QueryOptions {
        let _ = (st, redactor);
        let mut env = self.env.clone();
        env.extend(claude_context_environment(settings.context.as_ref()));
        QueryOptions { command: self.options.command.clone(), env: Some(with_todo_tools(with_loopback_outside_proxy(env))), ..Default::default() }
    }

    /// Starts one `claude -p` for the session: MCP bootstrap, spawn, init, MCP activation.
    async fn start_query(self: &Arc<Self>, resume: Option<String>, settings: SessionSettings) -> Result<(), ClaudeStartError> {
        let start_error = |message: String, exit: Option<(i32, Option<String>)>| ClaudeStartError {
            message,
            exit_code: exit.as_ref().map(|e| e.0),
            exit_detail: exit.and_then(|e| e.1),
        };
        let prepared = prepare_claude_mcp_servers(&settings.mcp_servers, &settings.mcp_credentials).map_err(|m| start_error(m, None))?;
        let redactor = Arc::new(ClaudeMcpRedactor::new(&prepared.secrets));
        let (workspace, session_id, code_mode, plan_effort) = {
            let mut st = self.lock();
            st.redactor = Some(redactor.clone());
            (st.workspace.clone(), st.session_id.clone(), st.code_mode_session, models::claude_effort_options(settings.effort.as_deref()))
        };
        let (effort, mut effort_settings) = plan_effort.map_err(|m| start_error(m, None))?;
        if code_mode {
            let mut s = effort_settings.take().unwrap_or_else(|| json!({}));
            s["env"] = json!({ "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE": "1" });
            effort_settings = Some(s);
        }
        let abort = CancellationToken::new();
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let phase = Arc::new(Mutex::new(Phase::Start));
        let mut bootstrap: Option<ClaudeMcpBootstrap> = None;

        let run = async {
            if !prepared.servers.is_empty() {
                let ids: Vec<String> = prepared.servers.keys().cloned().collect();
                bootstrap = Some(create_claude_mcp_bootstrap(&ids, &abort).await.map_err(|e| e.to_string())?);
            }
            let mut o = self.query_options(&self.lock(), &settings, &redactor);
            o.cwd = Some(workspace.clone());
            if let Some(b) = &bootstrap {
                o.mcp_servers = Some(b.servers.clone());
            }
            o.model = settings.model.clone();
            o.effort = effort.clone();
            o.settings = effort_settings.clone();
            o.system_prompt = Some(SystemPrompt::Preset { append: settings.instructions.clone(), exclude_dynamic_sections: None, snapshot: None });
            o.setting_sources = Some(vec!["user".into(), "project".into(), "local".into()]);
            o.plugins = settings.plugins.iter().map(|p| PluginDir { path: p.clone(), skip_mcp_discovery: false }).collect();
            o.persist_session = !settings.ephemeral;
            o.permission_mode = Some(permission_mode(settings.approval.unwrap_or(c::ApprovalMode::Ask)).into());
            o.allow_dangerously_skip_permissions = true;
            o.include_partial_messages = true;
            o.can_use_tool = true;
            o.additional_directories = vec![workspace.to_string_lossy().into_owned()];
            match (&resume, &session_id) {
                (Some(r), _) => o.resume = Some(r.clone()),
                (None, Some(s)) => o.session_id = Some(s.clone()),
                _ => {}
            }
            let stderr_redactor = Mutex::new(ClaudeMcpRedactor::new(&prepared.secrets));
            let me = self.clone();
            let tail = stderr_tail.clone();
            let on_stderr: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |chunk| {
                let redacted = stderr_redactor.lock().unwrap().push(chunk);
                let mut t = tail.lock().unwrap();
                t.push_str(&redacted);
                if t.len() > 4096 {
                    let cut = t.len() - 4096;
                    let cut = (cut..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(t.len());
                    t.drain(..cut);
                }
                drop(t);
                let line = redacted.trim_end();
                if !line.is_empty() {
                    me.log_raw(line.to_owned());
                }
            });
            let handler: Arc<dyn PermissionHandler> = Arc::new(Permissions { shared: Arc::downgrade(self) });
            let (query, messages) = (self.options.query_factory)(o, handler, Some(on_stderr)).map_err(|e| e.to_string())?;
            let generation = {
                let mut st = self.lock();
                st.query_generation += 1;
                let generation = st.query_generation;
                st.query = Some(query.clone());
                // A new process starts in the access level's mode; a plan turn enters plan mode again.
                st.plan_mode = false;
                st.query_cost_usd = match &resume {
                    Some(r) => session_cost(r),
                    None => Some(0.0),
                };
                generation
            };
            tokio::spawn(self.clone().consume(query.clone(), messages, generation));
            query.initialization_result().await.map_err(|e| e.to_string())?;
            if let Some(b) = &bootstrap {
                *phase.lock().unwrap() = Phase::Mcp;
                activate_claude_mcp_servers(query.as_ref(), &b.servers, &prepared.servers, &abort).await.map_err(|e| e.to_string())?;
            }
            {
                let mut st = self.lock();
                if st.query_generation != generation || abort.is_cancelled() {
                    return Err("Claude session is closed".to_owned());
                }
                self.settle_mcp(&mut st, query.clone(), generation);
            }
            if settings.effort.as_deref() == Some(models::CLAUDE_ULTRACODE_EFFORT) {
                self.confirm_ultracode(query.clone());
            }
            Ok::<(), String>(())
        };
        let timeout = self.options.startup_timeout;
        let result = match tokio::time::timeout(timeout, run).await {
            Ok(r) => r,
            Err(_) => {
                let budget = describe_duration(timeout);
                Err(if *phase.lock().unwrap() == Phase::Mcp {
                    format!("Claude Code started, but the project MCP servers did not connect within {budget}. Check them in Settings, then try again.")
                } else {
                    format!("Claude Code did not start within {budget}. It may be updating, or the computer is busy. Try again.")
                })
            }
        };
        if let Some(b) = bootstrap.take() {
            b.close().await;
        }
        if let Err(message) = result {
            abort.cancel();
            let message = redactor.redact(&message);
            let exit = process_exit_code(&message);
            if exit.is_some() {
                // The process may still be handing over what it wrote; a moment at most.
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let detail = last_line(&stderr_tail.lock().unwrap());
            return Err(start_error(message, exit.map(|c| (c, detail))));
        }
        Ok(())
    }

    /// The runtime can still decline Ultracode, for example after dynamic workflows were turned off.
    fn confirm_ultracode(self: &Arc<Self>, query: Arc<dyn QueryRuntime>) {
        let me = self.clone();
        tokio::spawn(async move {
            if let Ok(s) = query.get_settings().await
                && models::ultracode_applied(&s) == Some(false) {
                    me.log_raw("Claude Code did not turn Ultracode on for this session".into());
                }
        });
    }

    async fn consume(self: Arc<Self>, query: Arc<dyn QueryRuntime>, mut messages: MessageStream, generation: u64) {
        let mut failure: Option<String> = None;
        let mut ended_clean = true;
        loop {
            let item = messages.recv().await;
            let message = match item {
                Some(Ok(m)) => m,
                Some(Err(e)) => {
                    failure = Some(e.to_string());
                    ended_clean = false;
                    break;
                }
                None => break,
            };
            if message.get("type").and_then(Value::as_str) == Some("result") {
                let receipt = self.lock().stop_receipt.clone();
                if let Some(mut r) = receipt {
                    // Settled when the sender drops (the Stop call returned or gave up).
                    while r.changed().await.is_ok() {}
                }
            }
            let mut st = self.lock();
            if st.query_generation != generation || st.disposed {
                return;
            }
            self.on_message(&mut st, message);
        }
        let mut st = self.lock();
        if st.query_generation != generation || st.disposed {
            return;
        }
        match failure {
            Some(e) => self.fail_active_turn(&mut st, &e),
            None if ended_clean && st.active_turn_id.is_some() => self.fail_active_turn(&mut st, "Claude Code session ended before the turn completed."),
            None => {}
        }
        if st.query_generation == generation && st.query.is_some() {
            self.clear_stop_deadline(&mut st, true);
            st.query = None;
            if let Some(s) = st.subagents.as_mut() {
                s.end_session();
            }
            self.end_background_work(&mut st);
            self.settle_pending(&mut st, "Claude session disconnected.", false);
            self.send(SessionEvent::Disconnected);
        }
        drop(st);
        query.close();
    }

    fn close_query(&self, st: &mut State) {
        st.query_generation += 1;
        if let Some(q) = st.query.take() {
            q.close();
        }
    }

    async fn open_session(self: &Arc<Self>, thread_id: &str, session_id: &str, workspace: &Path, settings: SessionSettings, resume: Resume) -> api::Result<()> {
        {
            let st = self.lock();
            if st.query.is_some() {
                return Err(err("Claude adapter already has a session"));
            }
        }
        let tasks = if resume != Resume::No { tasks_from_transcript(session_id, &self.config_dir).await } else { vec![] };
        {
            let mut st = self.lock();
            st.tasks = tasks;
            st.pending_task_tools.clear();
            st.disposed = false;
            st.session_generation += 1;
            st.thread_id = thread_id.to_owned();
            st.last_turn_id = None;
            st.session_id = Some(session_id.to_owned());
            st.resume_on_restart = resume != Resume::No;
            st.code_mode_session = false;
            st.workspace = workspace.to_path_buf();
            st.reported_model = settings.model.clone();
            st.settings = settings.clone();
            st.redactor = Some(Arc::new(ClaudeMcpRedactor::new(&[])));
        }
        let first = self.start_query((resume != Resume::No).then(|| session_id.to_owned()), settings.clone()).await;
        let result = match first {
            Err(e) if resume != Resume::No && !self.lock().disposed && is_code_mode_session(&e.message) => {
                self.log_raw(format!("Claude session {session_id} was started in Code Mode; resuming it with Code Mode on"));
                {
                    let mut st = self.lock();
                    self.close_query(&mut st);
                    st.code_mode_session = true;
                }
                self.start_query(Some(session_id.to_owned()), settings.clone()).await
            }
            other => other,
        };
        let result = match result {
            Err(e) if resume == Resume::Yes && !self.lock().disposed && is_missing_conversation(&e.message) => {
                // A session whose first prompt never reached the CLI has no transcript, so
                // --resume can never succeed. Create it under the same id instead.
                self.log_raw(format!("Claude session {session_id} has no transcript yet; creating it"));
                {
                    let mut st = self.lock();
                    self.close_query(&mut st);
                    st.resume_on_restart = false;
                    st.tasks.clear();
                    st.pending_task_tools.clear();
                }
                self.start_query(None, settings).await
            }
            other => other,
        };
        if let Err(e) = result {
            self.dispose_inner().await;
            return Err(AdapterError::Other(e.into()));
        }
        Ok(())
    }

    async fn restart_session(self: &Arc<Self>, settings: SessionSettings) -> api::Result<()> {
        let (generation, resume) = {
            let mut st = self.lock();
            if st.active_turn_id.is_some() {
                return Err(err("Claude effort cannot change during a running turn"));
            }
            self.close_query(&mut st);
            let generation = st.query_generation;
            // A background agent's open requests end with the closed process.
            self.settle_pending(&mut st, "Claude session disconnected.", false);
            self.clear_streaming_state(&mut st);
            // Background agents and scheduled wake-ups run inside the closed process.
            if let Some(s) = st.subagents.as_mut() {
                s.end_session();
            }
            self.end_background_work(&mut st);
            // An unused session has no transcript yet, so it must keep --session-id.
            (generation, if st.resume_on_restart { st.session_id.clone() } else { None })
        };
        match self.start_query(resume, settings).await {
            Ok(()) => Ok(()),
            Err(e) => {
                {
                    let mut st = self.lock();
                    // dispose() drops every listener, so the owner must learn the session is gone
                    // first. consume() already announced it when the failed query ended on its own.
                    if !st.disposed && (st.query.is_some() || st.query_generation == generation) {
                        self.settle_pending(&mut st, "Claude session disconnected.", false);
                        self.send(SessionEvent::Disconnected);
                    }
                }
                self.dispose_inner().await;
                Err(AdapterError::Other(e.into()))
            }
        }
    }

    async fn dispose_inner(&self) {
        let query = {
            let mut st = self.lock();
            if st.disposed {
                return;
            }
            st.disposed = true;
            st.session_generation += 1;
            st.query_generation += 1;
            self.stop_mcp_settle(&mut st);
            self.clear_stop_deadline(&mut st, false);
            self.settle_pending(&mut st, "Claude session closed.", false);
            let query = st.query.take();
            self.settle_held_api_error(&mut st, false);
            self.complete_streaming_items(&mut st, c::ItemStatus::Failed, TurnStatus::Interrupted);
            if let Some(s) = st.subagents.as_mut() {
                s.end_session();
            }
            self.end_background_work(&mut st);
            st.active_turn_id = None;
            self.clear_streaming_state(&mut st);
            st.settings = SessionSettings::default();
            st.skill_names = None;
            st.terminal_commands = None;
            st.redactor = None;
            query
        };
        if let Some(q) = query {
            q.shutdown().await;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Resume {
    No,
    Yes,
    /// A copy just made, whose conversation a new empty session must not replace.
    Fork,
}

// ---------------------------------------------------------------------------------------------
// Public session

pub struct ClaudeSession {
    shared: Arc<Shared>,
}

impl ClaudeSession {
    fn new(options: ClaudeOptions) -> (Self, mpsc::UnboundedReceiver<SessionEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let env = options.env();
        let config_dir = CLAUDE_ACCOUNT_HOME.default_home(Some(&env));
        let shared = Arc::new_cyclic(|me| {
            let s = Shared { state: Mutex::new(State::default()), events: tx.clone(), options, env, config_dir, config_lock: tokio::sync::Mutex::new(()), me: me.clone() };
            *s.state.lock().unwrap() = s.new_state(&tx);
            s
        });
        (Self { shared }, rx)
    }

    fn thread(&self, thread_id: &str, workspace: &Path) -> c::Thread {
        serde_json::from_value(json!({
            "id": thread_id, "provider": "claude-code", "workspacePath": workspace.to_string_lossy(), "createdAt": now_ms(),
        }))
        .expect("thread shape")
    }

    async fn live_query(&self, thread_id: Option<&str>) -> api::Result<(Arc<dyn QueryRuntime>, Arc<ClaudeMcpRedactor>)> {
        // A start or an effort restart replaces the query; wait for it rather than report none.
        let _g = self.shared.config_lock.lock().await;
        let st = self.shared.lock();
        if let Some(t) = thread_id {
            self.shared.assert_thread(&st, t)?;
        }
        let (q, _) = self.shared.require_query(&st)?;
        Ok((q, st.redactor.clone().unwrap_or_else(|| Arc::new(ClaudeMcpRedactor::new(&[])))))
    }

    async fn apply_turn_options(&self, thread_id: &str, o: &TurnOptions) -> api::Result<()> {
        let (previous, query_before) = {
            let st = self.shared.lock();
            self.shared.assert_thread(&st, thread_id)?;
            if st.active_turn_id.is_some() {
                return Err(err("Claude already has a running turn"));
            }
            (st.settings.clone(), st.query_generation)
        };
        let mut next = previous.clone();
        if o.model.is_some() {
            next.model = o.model.clone();
        }
        if o.effort.is_some() {
            next.effort = o.effort.clone();
        }
        let _ = query_before;
        if previous.effort != next.effort {
            self.shared.restart_session(next.clone()).await?;
        } else if previous.model != next.model {
            let (q, generation) = self.shared.require_query(&self.shared.lock())?;
            q.set_model(next.model.as_deref()).await.map_err(|e| err(e.to_string()))?;
            if self.shared.lock().query_generation != generation {
                return Err(err("Claude session changed during model selection"));
            }
        }
        {
            let mut st = self.shared.lock();
            self.shared.assert_thread(&st, thread_id)?;
            st.settings = next.clone();
        }
        // Plan mode is a permission mode of its own: a plan turn enters it, the next turn without
        // `plan` goes back to the chat's access level.
        let plan_mode = self.shared.lock().plan_mode;
        if o.plan != plan_mode {
            let (q, generation) = self.shared.require_query(&self.shared.lock())?;
            let mode = if o.plan { "plan" } else { permission_mode(next.approval.unwrap_or(c::ApprovalMode::Ask)) };
            q.set_permission_mode(mode).await.map_err(|e| err(e.to_string()))?;
            let mut st = self.shared.lock();
            if st.query_generation != generation {
                return Err(err("Claude session changed during plan mode selection"));
            }
            self.shared.assert_thread(&st, thread_id)?;
            st.plan_mode = o.plan;
        }
        Ok(())
    }

    fn redacted(&self, e: impl std::fmt::Display) -> AdapterError {
        let st = self.shared.lock();
        err(self.shared.redact(&st, &e.to_string()))
    }
}

#[async_trait]
impl AgentSession for ClaudeSession {
    fn capabilities(&self) -> &c::Capabilities {
        &CLAUDE_CAPABILITIES
    }

    async fn prepare_turn(&self, thread_id: &str, o: &TurnOptions) -> api::Result<()> {
        // Let the owner collect losses from an effort restart before it composes this prompt.
        if o.effort.is_none() || o.effort == self.shared.lock().settings.effort {
            return Ok(());
        }
        let _g = self.shared.config_lock.lock().await;
        self.apply_turn_options(thread_id, o).await.map_err(|e| self.redacted(e))
    }

    async fn send_turn(&self, thread_id: &str, text: &str, attachments: &[String], o: &TurnOptions) -> api::Result<String> {
        let interrupt_count = self.shared.lock().interrupt_count;
        let _g = self.shared.config_lock.lock().await;
        let run = async {
            self.apply_turn_options(thread_id, o).await?;
            let (query, generation, session_id) = {
                let st = self.shared.lock();
                let (q, g) = self.shared.require_query(&st)?;
                (q, g, st.session_id.clone())
            };
            let message = claude_user_message(text, attachments, session_id.as_deref()).await.map_err(|e| err(e.to_string()))?;
            let mut st = self.shared.lock();
            self.shared.assert_thread(&st, thread_id)?;
            if st.query_generation != generation || st.interrupt_count != interrupt_count {
                return Err(err("Claude prompt preparation was interrupted"));
            }
            query.send_user(message);
            Ok(self.shared.start_turn(&mut st))
        };
        run.await.map_err(|e: AdapterError| self.redacted(e))
    }

    async fn steer(&self, thread_id: &str, text: &str, attachments: &[String]) -> api::Result<()> {
        let (turn_id, query, generation, interrupt_count, session_id) = {
            let st = self.shared.lock();
            self.shared.assert_thread(&st, thread_id)?;
            let turn_id = st.active_turn_id.clone().ok_or_else(|| err("there is no running Claude turn to steer"))?;
            let (q, g) = self.shared.require_query(&st)?;
            (turn_id, q, g, st.interrupt_count, st.session_id.clone())
        };
        let mut message = claude_user_message(text, attachments, session_id.as_deref()).await.map_err(|e| err(e.to_string()))?;
        let mut st = self.shared.lock();
        let current = st.query_generation == generation && st.active_turn_id.as_deref() == Some(turn_id.as_str()) && st.interrupt_count == interrupt_count;
        if !current {
            return Err(err("there is no running Claude turn to steer"));
        }
        message["priority"] = "now".into();
        let uuid = message["uuid"].as_str().unwrap_or_default().to_owned();
        query.send_user(message);
        st.turn_steers.insert(uuid, false);
        Ok(())
    }

    async fn interrupt(&self, _thread_id: &str) -> api::Result<()> {
        let (query, generation, turn_id, ended, deadline_id, receipt_tx) = {
            let mut st = self.shared.lock();
            st.interrupt_count += 1;
            let (Some(turn_id), Some(query)) = (st.active_turn_id.clone(), st.query.clone()) else { return Ok(()) };
            st.interrupt_requested = true;
            let ended = self.shared.await_stopped_run(&mut st, &turn_id);
            let deadline_id = st.stop_deadline.as_mut().map(|d| {
                d.asking += 1;
                d.id
            });
            let receipt_tx = (!st.turn_steers.is_empty()).then(|| {
                let (tx, rx) = watch::channel(false);
                st.stop_receipt = Some(rx);
                tx
            });
            (query, st.query_generation, turn_id, ended, deadline_id, receipt_tx)
        };
        // A request the CLI never answers must not hold Stop open: the deadline ends both.
        let mut ended = ended;
        let outcome = tokio::select! {
            r = query.interrupt() => Some(r),
            _ = async { let _ = ended.wait_for(|v| *v).await; } => None,
        };
        let mut st = self.shared.lock();
        if let (Some(id), Some(d)) = (deadline_id, st.stop_deadline.as_mut())
            && d.id == id {
                d.asking = d.asking.saturating_sub(1);
            }
        drop(receipt_tx);
        st.stop_receipt = None;
        match outcome {
            Some(Ok(receipt)) => {
                if let Some(d) = st.stop_deadline.as_mut().filter(|d| Some(d.id) == deadline_id) {
                    d.accepted = true;
                }
                if st.query_generation == generation && st.active_turn_id.as_deref() == Some(turn_id.as_str())
                    && let Some((queued, _)) = receipt
                        && queued.iter().any(|u| st.turn_steers.contains_key(u)) {
                            st.steers_outlive_run = true;
                        }
                Ok(())
            }
            Some(Err(e)) => {
                // The turn keeps running, so a later error result is real and must still surface.
                // Not when another Stop of the same run was accepted or is still being asked.
                let other_stop = st.stop_deadline.as_ref().is_some_and(|d| Some(d.id) == deadline_id && (d.accepted || d.asking > 0));
                if st.query_generation == generation && !other_stop {
                    st.interrupt_requested = false;
                    self.shared.clear_stop_deadline(&mut st, false);
                }
                Err(err(self.shared.redact(&st, &e.to_string())))
            }
            None => Ok(()),
        }
    }

    async fn list_mcp_servers(&self, thread_id: Option<&str>) -> api::Result<Vec<c::McpServer>> {
        let (query, redactor) = self.live_query(thread_id).await?;
        match query.mcp_server_status().await {
            Ok(statuses) => {
                {
                    let mut st = self.shared.lock();
                    st.mcp_pending = statuses.iter().any(|s| s.get("status").and_then(Value::as_str) == Some("pending"));
                }
                Ok(map_claude_mcp_servers_with(&statuses, &|t| redactor.redact(t)))
            }
            Err(e) => Err(err(redactor.redact(&e.to_string()))),
        }
    }

    fn is_mcp_loading(&self, _thread_id: Option<&str>) -> bool {
        let st = self.shared.lock();
        st.mcp_pending && st.mcp_settling.is_some()
    }

    async fn start_mcp_oauth(&self, server_id: &str, thread_id: &str) -> api::Result<(String, String)> {
        let (query, redactor) = self.live_query(Some(thread_id)).await?;
        let generation = self.shared.lock().query_generation;
        let shared = self.shared.clone();
        let shared_live = self.shared.clone();
        let redact = redactor.clone();
        let options = crate::mcp_auth::SignInOptions {
            redact: Arc::new(move |t: &str| redact.redact(t)),
            is_live: Arc::new(move || {
                let st = shared_live.lock();
                !st.disposed && st.query_generation == generation
            }),
            on_complete: Box::new(move |r: crate::mcp_auth::ClaudeMcpOAuthResult| {
                shared.send(SessionEvent::McpOAuth { server_id: r.server_id, login_id: r.login_id, success: r.success, error: r.error });
                shared.send(SessionEvent::McpChanged);
            }),
        };
        let sign_in = crate::mcp_auth::start_claude_mcp_sign_in(query, server_id, options).await.map_err(err)?;
        Ok((sign_in.login_id, sign_in.auth_url))
    }

    async fn sign_out_mcp_server(&self, server_id: &str, thread_id: &str) -> api::Result<()> {
        let (query, redactor) = self.live_query(Some(thread_id)).await?;
        query.mcp_clear_auth(server_id).await.map_err(|e| err(redactor.redact(&e.to_string())))?;
        self.shared.send(SessionEvent::McpChanged);
        Ok(())
    }

    /// Connects to the server again, with whatever sign-in is stored now. Claude refuses a
    /// server that waits for a sign-in ("Server status: needs-auth") and its status list already
    /// says so, so that is no error.
    async fn reconnect_mcp_server(&self, server_id: &str, thread_id: &str) -> api::Result<()> {
        let (query, redactor) = self.live_query(Some(thread_id)).await?;
        if let Err(e) = query.reconnect_mcp_server(server_id).await {
            let message = e.to_string();
            if !message.starts_with("Server status: needs-auth") {
                return Err(err(redactor.redact(&message)));
            }
        }
        self.shared.send(SessionEvent::McpChanged);
        Ok(())
    }

    async fn list_commands(&self, thread_id: Option<&str>) -> api::Result<Vec<c::ProviderCommand>> {
        let (query, redactor) = self.live_query(thread_id).await?;
        let hints = {
            let st = self.shared.lock();
            ClaudeCommandHints { skills: st.skill_names.clone(), terminal: st.terminal_commands.clone() }
        };
        // The runtime answers from the list it keeps current; this is not a CLI round trip.
        match query.supported_commands().await {
            Ok(commands) => Ok(map_claude_commands(&commands, &hints)),
            Err(e) => Err(err(redactor.redact(&e.to_string()))),
        }
    }

    fn resumable(&self) -> Option<bool> {
        None
    }

    fn has_background_work(&self) -> bool {
        Shared::has_background_work(&self.shared.lock())
    }

    fn respond_to_approval(&self, approval_id: &str, decision: c::ApprovalDecision) {
        let (pending, tool_use_id) = {
            let mut st = self.shared.lock();
            let Some(p) = st.pending_approvals.remove(approval_id) else { return };
            let t = p.tool_use_id.clone();
            (p, t)
        };
        self.shared.emit(c::DomainEvent::ApprovalResolved { id: approval_id.to_owned() });
        let class = match decision {
            c::ApprovalDecision::ApproveSession => "user_permanent",
            c::ApprovalDecision::Approve => "user_temporary",
            _ => "user_reject",
        };
        let abort = matches!(decision, c::ApprovalDecision::Abort);
        let result = match decision {
            c::ApprovalDecision::Approve | c::ApprovalDecision::ApproveSession => {
                let mut r = json!({ "behavior": "allow", "updatedInput": pending.input, "toolUseID": tool_use_id, "decisionClassification": class });
                if decision == c::ApprovalDecision::ApproveSession && !pending.suggestions.is_empty() {
                    r["updatedPermissions"] = Value::Array(pending.suggestions.clone());
                }
                r
            }
            _ => {
                let mut r = json!({
                    "behavior": "deny",
                    "message": if abort { "User cancelled tool execution." } else { "User declined tool execution." },
                    "toolUseID": tool_use_id, "decisionClassification": class,
                });
                if abort {
                    r["interrupt"] = true.into();
                }
                r
            }
        };
        let _ = pending.respond.send(result);
        if abort {
            let shared = self.shared.clone();
            tokio::spawn(async move {
                let session = ClaudeSession { shared: shared.clone() };
                if let Err(e) = session.interrupt("").await {
                    shared.log_raw(format!("Could not stop Claude: {e}"));
                }
            });
        }
    }

    fn respond_to_user_input(&self, request_id: &str, answers: HashMap<String, Vec<String>>) {
        let Some(pending) = self.shared.lock().pending_user_inputs.remove(request_id) else { return };
        self.shared.emit(c::DomainEvent::UserInputResolved { id: request_id.to_owned() });
        let mut input = pending.input.clone();
        let sdk_answers: Map<String, Value> = answers.into_iter().map(|(q, v)| (q, Value::String(v.join(", ")))).collect();
        if let Some(o) = input.as_object_mut() {
            o.insert("answers".into(), Value::Object(sdk_answers));
        }
        let _ = pending.respond.send(json!({
            "behavior": "allow", "updatedInput": input, "toolUseID": pending.tool_use_id, "decisionClassification": "user_temporary",
        }));
    }

    async fn set_approval(&self, approval: c::ApprovalMode) -> api::Result<()> {
        let _g = self.shared.config_lock.lock().await;
        let (query, generation, plan_mode, thread) = {
            let st = self.shared.lock();
            self.shared.assert_thread(&st, &st.thread_id)?;
            let (q, g) = self.shared.require_query(&st)?;
            (q, g, st.plan_mode, st.thread_id.clone())
        };
        // In plan mode the access level waits: it applies once a turn leaves plan mode.
        if !plan_mode {
            query.set_permission_mode(permission_mode(approval)).await.map_err(|e| self.redacted(e))?;
            if self.shared.lock().query_generation != generation {
                return Err(err("Claude session changed during permission selection"));
            }
        }
        let mut st = self.shared.lock();
        self.shared.assert_thread(&st, &thread)?;
        st.settings.approval = Some(approval);
        Ok(())
    }

    async fn dispose(&self) {
        self.shared.dispose_inner().await;
    }
}

// ---------------------------------------------------------------------------------------------
// Runtime

/// The Claude Code engine.
#[derive(Clone, Default)]
pub struct ClaudeCodeRuntime {
    pub options: ClaudeOptions,
}

impl ClaudeCodeRuntime {
    pub fn new(options: ClaudeOptions) -> Self {
        Self { options }
    }

    async fn open(&self, thread_id: String, session_id: String, workspace: &Path, o: &StartOptions, resume: Resume) -> api::Result<SessionHandle> {
        let (session, events) = ClaudeSession::new(self.options.clone());
        session.shared.open_session(&thread_id, &session_id, workspace, SessionSettings::from(o), resume).await?;
        let thread = session.thread(&thread_id, workspace);
        Ok(SessionHandle { thread, session: Box::new(session), events })
    }
}

#[async_trait]
impl ProviderRuntime for ClaudeCodeRuntime {
    async fn start(&self, workspace: &Path, o: StartOptions) -> api::Result<SessionHandle> {
        let session_id = uuid::Uuid::new_v4().to_string();
        self.open(format!("claude-{session_id}"), session_id, workspace, &o, Resume::No).await
    }

    async fn resume(&self, thread_id: &str, workspace: &Path, o: StartOptions) -> api::Result<SessionHandle> {
        let id = o.provider_session_id.clone().unwrap_or_else(|| thread_id.to_owned());
        let session_id = id.strip_prefix("claude-").unwrap_or(&id).to_owned();
        self.open(id, session_id, workspace, &o, Resume::Yes).await
    }

    /// Starts a new session that already holds the conversation of a saved one. The saved
    /// session may belong to another account; it stays as it was, the new session is a copy of it
    /// in this account's folder.
    async fn fork(&self, workspace: &Path, from: api::SavedSession, o: StartOptions) -> api::Result<SessionHandle> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let thread_id = format!("claude-{session_id}");
        let source = from.provider_session_id.strip_prefix("claude-").unwrap_or(&from.provider_session_id).to_owned();
        let env = self.options.env();
        let config_dir = CLAUDE_ACCOUNT_HOME.default_home(Some(&env));
        let from_home = match &from.account_home {
            Some(h) => PathBuf::from(h),
            None => CLAUDE_ACCOUNT_HOME.default_home(None),
        };
        let copy = crate::session_copy::copy_claude_session(&source, &from_home, &config_dir, &session_id, workspace)
            .await
            .map_err(err)?
            .ok_or_else(|| err("Claude Code has no saved conversation to carry on."))?;
        // The copy carries the source's total on, as a resumed session does.
        if let Some(carried) = session_cost(&source) {
            remember_session_cost(&session_id, carried);
        }
        match self.open(thread_id, session_id, workspace, &o, Resume::Fork).await {
            Ok(h) => Ok(h),
            Err(e) => {
                // Claude Code would list a copy that no chat runs on among its sessions.
                let _ = tokio::fs::remove_file(&copy).await;
                Err(e)
            }
        }
    }

    /// Asks the installed Claude runtime for its live model inventory without sending a prompt.
    /// With `refresh`, the caller already holds a list it keeps when this fails, so a discovery
    /// that cannot answer fails instead of answering with the catalog.
    async fn list_models(&self, _agent: Option<&str>, refresh: bool, _runtime: Option<&str>) -> api::Result<Vec<c::Model>> {
        let env = self.options.env();
        let key = env.get("CLAUDE_CONFIG_DIR").cloned().unwrap_or_default();
        let options = QueryOptions {
            command: self.options.command.clone(),
            cwd: std::env::current_dir().ok(),
            env: Some(with_todo_tools(with_loopback_outside_proxy(env))),
            persist_session: false,
            allowed_tools: vec![],
            mcp_servers: Some(Map::new()),
            strict_mcp_config: true,
            ..Default::default()
        };
        let handler: Arc<dyn PermissionHandler> = Arc::new(Permissions { shared: Weak::new() });
        let failure = match (self.options.query_factory)(options, handler, None) {
            Err(e) => e.to_string(),
            Ok((query, _messages)) => {
                let result = discover_models(query.as_ref()).await;
                query.shutdown().await;
                match result {
                    Ok(models) => {
                        models::remember_discovered(&key, models.clone());
                        return Ok(models);
                    }
                    Err(f) => f,
                }
            }
        };
        if let Some(previous) = models::last_discovered(&key) {
            tracing::warn!("Claude model discovery kept the last live list: {failure}");
            return Ok(previous);
        }
        // The caller's list may come from an earlier launch with the live alias ids, which the
        // catalog's versioned ids would replace.
        if refresh {
            return Err(err(format!("Claude model discovery did not answer: {failure}")));
        }
        tracing::warn!("Claude model discovery fell back to known values: {failure}");
        Ok(models::claude_models())
    }
}

async fn discover_models(query: &dyn QueryRuntime) -> Result<Vec<c::Model>, String> {
    let live = tokio::time::timeout(Duration::from_secs(30), query.supported_models())
        .await
        .map_err(|_| "Claude model discovery timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    if live.is_empty() {
        return Err("the runtime listed no models".into());
    }
    let ultracode = match tokio::time::timeout(Duration::from_secs(10), query.get_settings()).await {
        Ok(Ok(s)) => models::ultracode_available(&s),
        Ok(Err(e)) => {
            tracing::warn!("Claude Ultracode discovery failed; not offering it: {e}");
            false
        }
        Err(_) => {
            tracing::warn!("Claude Ultracode discovery failed; not offering it: Claude settings discovery timed out");
            false
        }
    };
    Ok(models::merge_claude_models(&live).into_iter().map(|m| models::with_ultracode(m, ultracode)).collect())
}

/// The task list a saved session ended with, read from its transcript.
async fn tasks_from_transcript(session_id: &str, config_dir: &Path) -> Vec<ClaudeTask> {
    let mut pending = HashMap::new();
    let mut tasks: Vec<ClaudeTask> = vec![];
    for row in crate::history::read_claude_session_records(session_id, config_dir).await {
        // The live stream marks a subagent row with parent_tool_use_id; the session file marks
        // that same row with isSidechain, and stores the tool payload on toolUseResult.
        if row.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let kind = row.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("assistant" | "user")) {
            continue;
        }
        let event = json!({ "type": kind, "message": row.get("message"), "tool_use_result": row.get("toolUseResult") });
        if kind == Some("assistant") {
            tasks::note_claude_task_tools(&mut pending, &event);
        } else if let Some(next) = tasks::apply_claude_task_result(&tasks, &mut pending, &event) {
            tasks = next;
        }
    }
    tasks
}
