//! `claude -p` driven directly (port of `cli-runtime.ts`). Print mode with stream-json on both
//! pipes is the protocol the Agent SDK speaks under its `query()`: user messages and control
//! requests go in as JSON lines; the session's messages, control answers and the CLI's own
//! requests (tool permission) come out. Captured from claude 2.1.310.
//!
//! [`ClaudeQuery`] is the real process. Everything that only needs the control requests (limit
//! read, project discovery, MCP sign-in) goes through the [`QueryRuntime`] trait so tests can
//! substitute a fake.
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use egoista_proc::{
    CliOptions, ExitInfo, LineReader, MAX_PROTOCOL_FRAME_BYTES, kill::ChildControl, platform::Env, process_env, spawn_cli,
};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

/// The SDK's grace between closing stdin and stopping a CLI that has not exited.
const GRACEFUL_EXIT: Duration = Duration::from_secs(2);
/// Messages buffered between the stdout reader and the session loop.
const MESSAGE_BUFFER: usize = 4096;

/// The SDK leaves these unanswered: they are for a remote machine serving the session's tools.
const UNANSWERED_REQUESTS: &[&str] =
    &["remote_tool_call", "remote_plumbing_call", "remote_tools_probe", "remote_tools_reannounce", "request_user_dialog"];

#[derive(Debug, Clone, thiserror::Error)]
pub enum QueryError {
    #[error("Query closed before response received")]
    Closed,
    /// The CLI answered a control request with an error.
    #[error("{0}")]
    Control(String),
    #[error("{0}")]
    Process(String),
}

/// `systemPrompt` of the SDK options, as the `initialize` request carries it.
#[derive(Debug, Clone)]
pub enum SystemPrompt {
    Text(String),
    Parts(Vec<String>),
    /// The preset prompt with an appendix.
    Preset { append: Option<String>, exclude_dynamic_sections: Option<bool>, snapshot: Option<Value> },
    Custom { prompt: Vec<String>, snapshot: Option<Value> },
}

#[derive(Debug, Clone)]
pub struct PluginDir {
    pub path: String,
    pub skip_mcp_discovery: bool,
}

/// The SDK `Options` subset the adapter and the read-only probes use.
#[derive(Debug, Clone)]
pub struct QueryOptions {
    pub command: String,
    pub cwd: Option<PathBuf>,
    /// The complete environment; the process's own when absent.
    pub env: Option<Env>,
    pub effort: Option<String>,
    pub model: Option<String>,
    /// A permission handler is attached: ask the host for each tool use.
    pub can_use_tool: bool,
    pub resume: Option<String>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    /// `mcpServers`; `None` passes no flag, an empty object passes none either (as the SDK).
    pub mcp_servers: Option<Map<String, Value>>,
    pub setting_sources: Option<Vec<String>>,
    pub strict_mcp_config: bool,
    pub permission_mode: Option<String>,
    pub allow_dangerously_skip_permissions: bool,
    pub include_partial_messages: bool,
    pub additional_directories: Vec<String>,
    pub plugins: Vec<PluginDir>,
    pub session_id: Option<String>,
    pub persist_session: bool,
    pub settings: Option<Value>,
    pub system_prompt: Option<SystemPrompt>,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            command: "claude".into(),
            cwd: None,
            env: None,
            effort: None,
            model: None,
            can_use_tool: false,
            resume: None,
            allowed_tools: vec![],
            disallowed_tools: vec![],
            mcp_servers: None,
            setting_sources: None,
            strict_mcp_config: false,
            permission_mode: None,
            allow_dangerously_skip_permissions: false,
            include_partial_messages: false,
            additional_directories: vec![],
            plugins: vec![],
            session_id: None,
            persist_session: true,
            settings: None,
            system_prompt: None,
        }
    }
}

/// The flags the SDK builds for the same options, after `-p`.
pub fn claude_cli_args(o: &QueryOptions) -> Vec<String> {
    let mut args: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose", "--input-format", "stream-json"]
        .into_iter()
        .map(String::from)
        .collect();
    if let Some(v) = o.effort.as_deref().filter(|v| !v.is_empty()) {
        args.push(format!("--effort={v}"));
    }
    if let Some(v) = o.model.as_deref().filter(|v| !v.is_empty()) {
        args.push(format!("--model={v}"));
    }
    if o.can_use_tool {
        args.push("--permission-prompt-tool=stdio".into());
    }
    if let Some(v) = o.resume.as_deref().filter(|v| !v.is_empty()) {
        args.push(format!("--resume={v}"));
    }
    if !o.allowed_tools.is_empty() {
        args.push(format!("--allowedTools={}", o.allowed_tools.join(",")));
    }
    if !o.disallowed_tools.is_empty() {
        args.push(format!("--disallowedTools={}", o.disallowed_tools.join(",")));
    }
    if let Some(servers) = o.mcp_servers.as_ref().filter(|s| !s.is_empty()) {
        args.push("--mcp-config".into());
        args.push(json!({ "mcpServers": servers }).to_string());
    }
    if let Some(sources) = &o.setting_sources {
        args.push(format!("--setting-sources={}", sources.join(",")));
    }
    if o.strict_mcp_config {
        args.push("--strict-mcp-config".into());
    }
    if let Some(v) = o.permission_mode.as_deref().filter(|v| !v.is_empty()) {
        args.push(format!("--permission-mode={v}"));
    }
    if o.allow_dangerously_skip_permissions {
        args.push("--allow-dangerously-skip-permissions".into());
    }
    if o.include_partial_messages {
        args.push("--include-partial-messages".into());
    }
    for d in &o.additional_directories {
        args.push(format!("--add-dir={d}"));
    }
    for p in &o.plugins {
        let flag = if p.skip_mcp_discovery { "--plugin-dir-no-mcp" } else { "--plugin-dir" };
        args.push(format!("{flag}={}", p.path));
    }
    if let Some(v) = o.session_id.as_deref().filter(|v| !v.is_empty()) {
        args.push(format!("--session-id={v}"));
    }
    if !o.persist_session {
        args.push("--no-session-persistence".into());
    }
    if let Some(settings) = &o.settings {
        args.push("--settings".into());
        args.push(match settings {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        });
    }
    args
}

/// What the SDK sends at startup for the same system prompt option.
pub fn initialize_request(system_prompt: Option<&SystemPrompt>) -> Value {
    let mut out = Map::new();
    out.insert("subtype".into(), "initialize".into());
    match system_prompt {
        None => {
            out.insert("systemPrompt".into(), json!([""]));
        }
        Some(SystemPrompt::Text(s)) => {
            out.insert("systemPrompt".into(), json!([s]));
        }
        Some(SystemPrompt::Parts(p)) => {
            out.insert("systemPrompt".into(), json!(p));
        }
        Some(SystemPrompt::Custom { prompt, snapshot }) => {
            out.insert("systemPrompt".into(), json!(prompt));
            if let Some(s) = snapshot {
                out.insert("systemPromptSnapshot".into(), s.clone());
            }
        }
        Some(SystemPrompt::Preset { append, exclude_dynamic_sections, snapshot }) => {
            if let Some(s) = snapshot {
                out.insert("systemPromptSnapshot".into(), s.clone());
            }
            if let Some(a) = append {
                out.insert("appendSystemPrompt".into(), a.clone().into());
            }
            if let Some(e) = exclude_dynamic_sections {
                out.insert("excludeDynamicSections".into(), (*e).into());
            }
        }
    }
    Value::Object(out)
}

/// The environment the CLI starts with: the SDK drops `NODE_OPTIONS` and `DEBUG`.
pub fn cli_environment(env: Option<&Env>) -> Env {
    let mut next = env.cloned().unwrap_or_else(process_env);
    next.remove("NODE_OPTIONS");
    next.remove("DEBUG");
    next
}

/// What `mcp_authenticate` answered (claude 2.1.336).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpAuthentication {
    pub auth_url: Option<String>,
    pub requires_user_action: Option<bool>,
    pub callback_expected: Option<bool>,
}

/// A `can_use_tool` request from the CLI.
#[derive(Debug, Clone, Default)]
pub struct ToolPermissionRequest {
    pub request_id: String,
    pub tool_name: String,
    pub input: Value,
    pub tool_use_id: String,
    pub suggestions: Option<Vec<Value>>,
    pub blocked_path: Option<String>,
    pub decision_reason: Option<String>,
    pub title: Option<String>,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub agent_id: Option<String>,
}

#[async_trait]
pub trait PermissionHandler: Send + Sync {
    /// The `PermissionResult` JSON (`{behavior: 'allow'|'deny', ...}`); `Ok(None)` leaves the
    /// request unanswered. `cancel` fires when the CLI withdraws the request or the query closes.
    async fn can_use_tool(&self, request: ToolPermissionRequest, cancel: CancellationToken) -> Result<Option<Value>, String>;
}

/// The controls of a running query, without the process behind them.
#[async_trait]
pub trait QueryRuntime: Send + Sync {
    /// Sends a control request and waits for its answer.
    async fn request(&self, request: Value) -> Result<Value, QueryError>;
    /// The answer to `initialize` (commands, models, ...).
    async fn initialization_result(&self) -> Result<Value, QueryError>;
    /// The latest `commands_changed` list, when one arrived.
    fn latest_commands(&self) -> Option<Vec<Value>>;
    /// Queues one user message line on stdin.
    fn send_user(&self, message: Value);
    /// Closes stdin; a CLI still running after the grace is stopped.
    fn close(&self);
    /// Closes and waits until the whole process tree is gone.
    async fn shutdown(&self) {
        self.close();
    }

    /// `still_queued` / `cancelled` ids, or `None` when the answer had another shape.
    async fn interrupt(&self) -> Result<Option<(Vec<String>, Option<Vec<String>>)>, QueryError> {
        let r = self.request(json!({ "subtype": "interrupt" })).await?;
        let strings = |v: &Value| -> Option<Vec<String>> {
            v.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
        };
        let Some(queued) = r.get("still_queued").and_then(strings) else { return Ok(None) };
        Ok(Some((queued, r.get("cancelled").and_then(strings))))
    }
    async fn set_model(&self, model: Option<&str>) -> Result<(), QueryError> {
        self.request(json!({ "subtype": "set_model", "model": model })).await.map(drop)
    }
    async fn set_permission_mode(&self, mode: &str) -> Result<(), QueryError> {
        self.request(json!({ "subtype": "set_permission_mode", "mode": mode })).await.map(drop)
    }
    async fn supported_models(&self) -> Result<Vec<Value>, QueryError> {
        let init = self.initialization_result().await?;
        Ok(init.get("models").and_then(Value::as_array).cloned().unwrap_or_default())
    }
    async fn supported_commands(&self) -> Result<Vec<Value>, QueryError> {
        let init = self.initialization_result().await?;
        Ok(self.latest_commands().unwrap_or_else(|| init.get("commands").and_then(Value::as_array).cloned().unwrap_or_default()))
    }
    async fn mcp_server_status(&self) -> Result<Vec<Value>, QueryError> {
        let r = self.request(json!({ "subtype": "mcp_status" })).await?;
        Ok(r.get("mcpServers").and_then(Value::as_array).cloned().unwrap_or_default())
    }
    async fn set_mcp_servers(&self, servers: Value) -> Result<Value, QueryError> {
        self.request(json!({ "subtype": "mcp_set_servers", "servers": servers })).await
    }
    async fn reconnect_mcp_server(&self, server_name: &str) -> Result<(), QueryError> {
        self.request(json!({ "subtype": "mcp_reconnect", "serverName": server_name })).await.map(drop)
    }
    async fn mcp_authenticate(&self, server_name: &str) -> Result<Option<McpAuthentication>, QueryError> {
        let r = self.request(json!({ "subtype": "mcp_authenticate", "serverName": server_name })).await?;
        if !r.is_object() {
            return Ok(None);
        }
        Ok(Some(McpAuthentication {
            auth_url: r.get("authUrl").and_then(Value::as_str).map(String::from),
            requires_user_action: r.get("requiresUserAction").and_then(Value::as_bool),
            callback_expected: r.get("callbackExpected").and_then(Value::as_bool),
        }))
    }
    async fn mcp_clear_auth(&self, server_name: &str) -> Result<Value, QueryError> {
        self.request(json!({ "subtype": "mcp_clear_auth", "serverName": server_name })).await
    }
    async fn get_settings(&self) -> Result<Value, QueryError> {
        self.request(json!({ "subtype": "get_settings" })).await
    }
    async fn get_usage(&self, skip_behaviors: bool) -> Result<Value, QueryError> {
        let mut r = json!({ "subtype": "get_usage" });
        if skip_behaviors {
            r["skip_behaviors"] = true.into();
        }
        self.request(r).await
    }
}

/// Starts queries; the read-only probes take one so tests can pass a fake.
pub type QueryFactory = Arc<dyn Fn(QueryOptions) -> Result<(Arc<dyn QueryRuntime>, Option<MessageStream>), QueryError> + Send + Sync>;

/// Receives what the process writes to stderr.
pub type StderrSink = Arc<dyn Fn(&str) + Send + Sync>;

/// The session's messages in arrival order; the last item may be an error.
pub type MessageStream = mpsc::Receiver<Result<Value, QueryError>>;

/// The factory every probe uses outside tests: no permission handler.
pub fn default_query_factory() -> QueryFactory {
    Arc::new(|options| {
        let (q, m) = ClaudeQuery::spawn(options, None, None)?;
        Ok((q as Arc<dyn QueryRuntime>, Some(m)))
    })
}

type Pending = HashMap<String, oneshot::Sender<Result<Value, QueryError>>>;

struct Inner {
    stdin: mpsc::UnboundedSender<String>,
    pending: Mutex<Pending>,
    answering: Mutex<HashMap<String, CancellationToken>>,
    closed: AtomicBool,
    close_signal: Notify,
    commands: Mutex<Option<Vec<Value>>>,
    init: watch::Sender<Option<Result<Value, QueryError>>>,
    control: ChildControl,
    handler: Option<Arc<dyn PermissionHandler>>,
}

/// A running `claude -p` process.
pub struct ClaudeQuery {
    inner: Arc<Inner>,
}

impl ClaudeQuery {
    /// Spawns the CLI, sends `initialize`, and starts the reader. Must run inside Tokio.
    pub fn spawn(
        options: QueryOptions,
        handler: Option<Arc<dyn PermissionHandler>>,
        on_stderr: Option<StderrSink>,
    ) -> Result<(Arc<Self>, MessageStream), QueryError> {
        let args = claude_cli_args(&QueryOptions { can_use_tool: handler.is_some() || options.can_use_tool, ..options.clone() });
        let cli = CliOptions { cwd: options.cwd.clone(), env: cli_environment(options.env.as_ref()), replace_env: true, ..Default::default() };
        let child = spawn_cli(&options.command, &args, &cli).map_err(|e| QueryError::Process(e.to_string()))?;
        let (control, stdin, stdout, stderr) = child.into_parts();
        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
        let (init_tx, _) = watch::channel(None);
        let inner = Arc::new(Inner {
            stdin: stdin_tx,
            pending: Mutex::new(HashMap::new()),
            answering: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            close_signal: Notify::new(),
            commands: Mutex::new(None),
            init: init_tx,
            control,
            handler,
        });
        // Writer: lines in order; ends (closing stdin) when every sender is gone.
        if let Some(mut stdin) = stdin {
            tokio::spawn(async move {
                while let Some(line) = stdin_rx.recv().await {
                    if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                        break;
                    }
                }
                let _ = stdin.shutdown().await;
            });
        }
        if let Some(mut stderr) = stderr {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if let Some(f) = &on_stderr {
                        f(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            });
        }
        let (msg_tx, msg_rx) = mpsc::channel(MESSAGE_BUFFER);
        let query = Arc::new(Self { inner: inner.clone() });
        // initialize
        {
            let q = query.clone();
            let request = initialize_request(options.system_prompt.as_ref());
            tokio::spawn(async move {
                let result = q.inner.request(request).await;
                if let Ok(response) = &result {
                    let pending = response.get("pending_permission_requests").and_then(Value::as_array).cloned().unwrap_or_default();
                    for r in pending {
                        q.inner.clone().on_control_request(r);
                    }
                }
                q.inner.init.send_replace(Some(result));
            });
        }
        if let Some(stdout) = stdout {
            tokio::spawn(read_loop(inner, stdout, msg_tx));
        }
        Ok((query, msg_rx))
    }

    /// Ends the input; the session finishes after the turn in flight.
    pub fn end_input(&self) {
        // Dropping every sender is not possible (the query holds one), so close the process side.
        self.inner.close();
    }
}

#[async_trait]
impl QueryRuntime for ClaudeQuery {
    async fn request(&self, request: Value) -> Result<Value, QueryError> {
        self.inner.request(request).await
    }
    async fn initialization_result(&self) -> Result<Value, QueryError> {
        let mut rx = self.inner.init.subscribe();
        let v = rx.wait_for(Option::is_some).await.map_err(|_| QueryError::Closed)?;
        v.clone().unwrap_or(Err(QueryError::Closed))
    }
    fn latest_commands(&self) -> Option<Vec<Value>> {
        self.inner.commands.lock().unwrap().clone()
    }
    fn send_user(&self, message: Value) {
        self.inner.write(&message);
    }
    fn close(&self) {
        self.inner.close();
    }
    async fn shutdown(&self) {
        self.inner.close();
        let _ = self.inner.control.kill_tree().await;
    }
}

impl Drop for ClaudeQuery {
    fn drop(&mut self) {
        self.inner.close();
    }
}

impl Inner {
    fn write(&self, message: &Value) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut line = message.to_string();
        line.push('\n');
        let _ = self.stdin.send(line);
    }

    async fn request(&self, request: Value) -> Result<Value, QueryError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(QueryError::Closed);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        self.write(&json!({ "type": "control_request", "request_id": id, "request": request }));
        // `close` may have drained the map between the check and the insert.
        if self.closed.load(Ordering::Acquire) {
            self.pending.lock().unwrap().remove(&id);
            return Err(QueryError::Closed);
        }
        rx.await.unwrap_or(Err(QueryError::Closed))
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        for (_, t) in self.answering.lock().unwrap().drain() {
            t.cancel();
        }
        for (_, p) in self.pending.lock().unwrap().drain() {
            let _ = p.send(Err(QueryError::Closed));
        }
        self.close_signal.notify_waiters();
        // The writer ends once `closed` makes `write` a no-op and the channel is dropped with
        // the query; closing stdin explicitly is the grace path: stop the tree if it lingers.
        let control = self.control.clone();
        if control.has_exited() {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                tokio::select! {
                    _ = control.wait() => {}
                    _ = tokio::time::sleep(GRACEFUL_EXIT) => { let _ = control.kill_tree().await; }
                }
            });
        }
    }

    /// Answers a request from the CLI on its own task.
    fn on_control_request(self: Arc<Self>, request: Value) {
        let Some(id) = request.get("request_id").and_then(Value::as_str).map(String::from) else { return };
        let Some(body) = request.get("request").cloned() else { return };
        let subtype = body.get("subtype").and_then(Value::as_str).unwrap_or_default().to_owned();
        if UNANSWERED_REQUESTS.contains(&subtype.as_str()) {
            return;
        }
        let token = CancellationToken::new();
        {
            let mut answering = self.answering.lock().unwrap();
            if answering.contains_key(&id) {
                return;
            }
            answering.insert(id.clone(), token.clone());
        }
        tokio::spawn(async move {
            let reply = self.respond(&subtype, &body, &id, token.clone()).await;
            {
                let mut answering = self.answering.lock().unwrap();
                if answering.get(&id).is_some_and(|t| *t == token) {
                    answering.remove(&id);
                }
            }
            let reply = match reply {
                Ok(None) => return,
                Ok(Some(response)) => json!({ "subtype": "success", "request_id": id, "response": response }),
                Err(error) => json!({ "subtype": "error", "request_id": id, "error": error }),
            };
            self.write(&json!({ "type": "control_response", "response": reply }));
        });
    }

    async fn respond(&self, subtype: &str, body: &Value, request_id: &str, cancel: CancellationToken) -> Result<Option<Value>, String> {
        let text = |k: &str| body.get(k).and_then(Value::as_str).map(String::from);
        match subtype {
            "can_use_tool" => {
                let Some(handler) = &self.handler else { return Err("canUseTool callback is not provided.".into()) };
                let (Some(tool_name), Some(tool_use_id), Some(input)) =
                    (text("tool_name"), text("tool_use_id"), body.get("input").filter(|v| v.is_object()))
                else {
                    return Err("Invalid can_use_tool request".into());
                };
                let request = ToolPermissionRequest {
                    request_id: request_id.into(),
                    tool_name,
                    input: input.clone(),
                    tool_use_id: tool_use_id.clone(),
                    suggestions: body.get("permission_suggestions").and_then(Value::as_array).cloned(),
                    blocked_path: text("blocked_path"),
                    decision_reason: text("decision_reason"),
                    title: text("title"),
                    display_name: text("display_name"),
                    description: text("description"),
                    agent_id: text("agent_id"),
                };
                let result = handler.can_use_tool(request, cancel).await?;
                Ok(result.map(|mut r| {
                    if let Some(o) = r.as_object_mut() {
                        o.insert("toolUseID".into(), tool_use_id.into());
                    }
                    r
                }))
            }
            "elicitation" => Ok(Some(json!({ "action": "decline" }))),
            "hook_callback" => Err(format!("No hook callback found for ID: {}", text("callback_id").unwrap_or_default())),
            "mcp_message" => Err(format!("SDK MCP server not found: {}", text("server_name").unwrap_or_default())),
            other => Err(format!("Unsupported control request subtype: {other}")),
        }
    }
}

fn error_text(result: &Value) -> Option<String> {
    if result.get("subtype").and_then(Value::as_str) == Some("success") {
        return result.get("result").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    }
    let text = result
        .get("errors")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|e| e.as_str()).map(str::trim).filter(|e| !e.is_empty()).collect::<Vec<_>>().join("; "))
        .unwrap_or_default();
    (!text.is_empty()).then_some(text)
}

/// Nothing when it exited cleanly or was closed here.
fn exit_error(closed: bool, exit: ExitInfo, error_result: Option<&str>) -> Option<QueryError> {
    if closed {
        return None;
    }
    let failed = exit.signal.is_some() || exit.code.is_some_and(|c| c != 0);
    if let Some(text) = error_result.filter(|_| failed) {
        return Some(QueryError::Process(format!("Claude Code returned an error result: {text}")));
    }
    if let Some(code) = exit.code.filter(|c| *c != 0) {
        return Some(QueryError::Process(format!("Claude Code process exited with code {code}")));
    }
    exit.signal.map(|s| QueryError::Process(format!("Claude Code process terminated by signal {s}")))
}

/// Every streamed delta passes here, so a plain message costs one parse and a type check; only
/// control traffic, results and command lists are inspected further.
async fn read_loop(inner: Arc<Inner>, stdout: tokio::process::ChildStdout, tx: mpsc::Sender<Result<Value, QueryError>>) {
    let mut lines = LineReader::new(stdout, MAX_PROTOCOL_FRAME_BYTES);
    let mut tx = Some(tx);
    let mut error_result: Option<String> = None;
    loop {
        let line = tokio::select! {
            l = lines.next_line() => l,
            _ = inner.close_signal.notified(), if tx.is_some() => { tx = None; continue; }
        };
        let line = match line {
            Ok(Some(l)) => l,
            _ => break,
        };
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(trimmed) else { continue };
        let Some(kind) = value.get("type").and_then(Value::as_str) else { continue };
        match kind {
            "control_response" => {
                let Some(response) = value.get("response") else { continue };
                let Some(id) = response.get("request_id").and_then(Value::as_str) else { continue };
                let Some(pending) = inner.pending.lock().unwrap().remove(id) else { continue };
                let answer = match response.get("subtype").and_then(Value::as_str) {
                    Some("success") => Ok(response.get("response").cloned().unwrap_or(Value::Null)),
                    Some("error") => Err(QueryError::Control(response.get("error").and_then(Value::as_str).unwrap_or_default().to_owned())),
                    _ => continue,
                };
                let _ = pending.send(answer);
                continue;
            }
            "control_request" => {
                inner.clone().on_control_request(value);
                continue;
            }
            "control_cancel_request" => {
                if let Some(id) = value.get("request_id").and_then(Value::as_str)
                    && let Some(t) = inner.answering.lock().unwrap().remove(id) {
                        t.cancel();
                    }
                continue;
            }
            "keep_alive" | "transcript_mirror" => continue,
            _ => {}
        }
        if kind == "result" {
            error_result = if value.get("is_error").and_then(Value::as_bool) == Some(true) { error_text(&value) } else { None };
        } else {
            error_result = None;
        }
        if kind == "system" {
            let subtype = value.get("subtype").and_then(Value::as_str);
            if subtype == Some("commands_changed")
                && let Some(c) = value.get("commands").and_then(Value::as_array) {
                    *inner.commands.lock().unwrap() = Some(c.clone());
                }
            if subtype == Some("session_state_changed") && value.get("sdk_host_only").and_then(Value::as_bool) == Some(true) {
                continue;
            }
        }
        if let Some(t) = &tx
            && t.send(Ok(value)).await.is_err() {
                tx = None;
            }
    }
    let exit = inner.control.wait().await;
    let closed = inner.closed.load(Ordering::Acquire);
    let error = exit_error(closed, exit, error_result.as_deref());
    if let (Some(t), Some(e)) = (&tx, &error) {
        let _ = t.send(Err(e.clone())).await;
    }
    // finish(): fail what is still waiting, then the stream ends when `tx` drops.
    inner.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_follow_sdk_order() {
        let o = QueryOptions {
            effort: Some("high".into()),
            model: Some("sonnet".into()),
            can_use_tool: true,
            resume: Some("abc".into()),
            allowed_tools: vec!["Read".into(), "Grep".into()],
            setting_sources: Some(vec![]),
            strict_mcp_config: true,
            permission_mode: Some("plan".into()),
            include_partial_messages: true,
            additional_directories: vec!["/x".into()],
            plugins: vec![PluginDir { path: "/p".into(), skip_mcp_discovery: true }],
            persist_session: false,
            settings: Some(json!({ "a": 1 })),
            mcp_servers: Some(Map::from_iter([("s".to_string(), json!({ "type": "http" }))])),
            ..Default::default()
        };
        assert_eq!(
            claude_cli_args(&o),
            [
                "-p", "--output-format", "stream-json", "--verbose", "--input-format", "stream-json", "--effort=high",
                "--model=sonnet", "--permission-prompt-tool=stdio", "--resume=abc", "--allowedTools=Read,Grep",
                "--mcp-config", r#"{"mcpServers":{"s":{"type":"http"}}}"#, "--setting-sources=", "--strict-mcp-config",
                "--permission-mode=plan", "--include-partial-messages", "--add-dir=/x", "--plugin-dir-no-mcp=/p",
                "--no-session-persistence", "--settings", r#"{"a":1}"#,
            ]
        );
    }

    #[test]
    fn initialize_shapes() {
        assert_eq!(initialize_request(None), json!({ "subtype": "initialize", "systemPrompt": [""] }));
        assert_eq!(
            initialize_request(Some(&SystemPrompt::Preset { append: Some("x".into()), exclude_dynamic_sections: Some(true), snapshot: None })),
            json!({ "subtype": "initialize", "appendSystemPrompt": "x", "excludeDynamicSections": true })
        );
    }

    #[test]
    fn exit_errors() {
        let bad = ExitInfo { code: Some(1), signal: None };
        assert!(exit_error(true, bad, None).is_none());
        assert_eq!(
            exit_error(false, bad, Some("boom")).unwrap().to_string(),
            "Claude Code returned an error result: boom"
        );
        assert_eq!(exit_error(false, bad, None).unwrap().to_string(), "Claude Code process exited with code 1");
        assert!(exit_error(false, ExitInfo { code: Some(0), signal: None }, Some("x")).is_none());
    }

    #[test]
    fn environment_drops_node_options() {
        let env = Env::from([("NODE_OPTIONS".into(), "x".into()), ("A".into(), "1".into())]);
        assert_eq!(cli_environment(Some(&env)), Env::from([("A".into(), "1".into())]));
    }

    /// A fake CLI that answers `initialize` and echoes one assistant message.
    #[cfg(unix)]
    #[tokio::test]
    async fn talks_to_a_fake_cli() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nwhile IFS= read -r line; do\n case \"$line\" in\n *'\"initialize\"'*) id=$(printf '%s' \"$line\" | sed 's/.*\"request_id\":\"\\([^\"]*\\)\".*/\\1/'); printf '{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"%s\",\"response\":{\"commands\":[],\"models\":[]}}}\\n' \"$id\";;\n *'\"user\"'*) printf '{\"type\":\"assistant\"}\\n{\"type\":\"result\",\"subtype\":\"success\"}\\n';;\n esac\ndone\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let options = QueryOptions { command: script.to_string_lossy().into_owned(), ..Default::default() };
        let (q, mut messages) = ClaudeQuery::spawn(options, None, None).unwrap();
        let init = q.initialization_result().await.unwrap();
        assert_eq!(init["models"], json!([]));
        q.send_user(json!({ "type": "user", "message": { "role": "user", "content": "hi" } }));
        assert_eq!(messages.recv().await.unwrap().unwrap()["type"], "assistant");
        assert_eq!(messages.recv().await.unwrap().unwrap()["type"], "result");
        q.shutdown().await;
        assert!(matches!(q.request(json!({})).await, Err(QueryError::Closed)));
        assert!(messages.recv().await.is_none());
    }
}
