//! What Claude Code loads for a project: its commands and skills, and its MCP servers.
//!
//! Starts Claude Code in the project without a prompt, the way a chat would load its
//! settings, and reads its command list and MCP status. Nothing is sent, so nothing is
//! billed; the process tree is stopped before this returns.
use std::sync::Arc;
use std::time::Duration;

use egoista_contracts as c;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::account_home::with_claude_account;
use crate::cli_runtime::{QueryError, QueryFactory, QueryOptions, QueryRuntime, default_query_factory};
use crate::inventory::{ClaudeCommandHints, map_claude_commands, map_claude_mcp_servers};

/// What Claude Code loads for a project.
#[derive(Debug, Clone, Default)]
pub struct ClaudeProjectInventory {
    pub commands: Vec<c::ProviderCommand>,
    pub servers: Vec<c::McpServer>,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum DiscoveryError {
    /// Claude did not answer within its time (`message` says which request).
    #[error("{0}")]
    Timeout(&'static str),
    #[error("Claude project discovery was canceled")]
    Canceled,
    #[error(transparent)]
    Query(#[from] QueryError),
}

/// Claude answered init while servers still start; the final answer follows.
pub type OnUpdate = Arc<dyn Fn(&ClaudeProjectInventory) + Send + Sync>;

#[derive(Default, Clone)]
pub struct ClaudeProjectDiscoveryOptions {
    pub cancel: Option<CancellationToken>,
    pub on_update: Option<OnUpdate>,
    /// Starts the query; tests pass a fake. Default: the `claude` CLI.
    pub create_query: Option<QueryFactory>,
    /// The environment the CLI inherits; this process's when absent.
    pub environment: Option<egoista_proc::Env>,
    /// Load what the account in this config folder loads. Absent: the default account.
    pub account_home: Option<String>,
    /// Claude needs 9-15 s to answer init on a warm machine, longer under load.
    pub init_timeout: Option<Duration>,
    /// How long servers may keep starting after init before the answer is final.
    pub settle: Option<Duration>,
    pub poll: Option<Duration>,
}

const INIT_TIMEOUT: Duration = Duration::from_secs(30);
const SETTLE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(500);

/// The same settings a chat in this project loads, so the same servers. Nothing restricts or
/// adds to Claude's own MCP configuration.
fn probe_options(project_path: &str, options: &ClaudeProjectDiscoveryOptions) -> QueryOptions {
    let base = options.environment.clone().unwrap_or_else(egoista_proc::process_env);
    QueryOptions {
        cwd: Some(project_path.into()),
        env: Some(with_claude_account(base, options.account_home.as_deref())),
        setting_sources: Some(vec!["user".into(), "project".into(), "local".into()]),
        persist_session: false,
        permission_mode: Some("default".into()),
        ..Default::default()
    }
}

pub async fn discover_claude_project(
    project_path: &str,
    options: &ClaudeProjectDiscoveryOptions,
) -> Result<ClaudeProjectInventory, DiscoveryError> {
    let cancel = options.cancel.clone().unwrap_or_default();
    if cancel.is_cancelled() {
        return Err(DiscoveryError::Canceled);
    }
    let factory = options.create_query.clone().unwrap_or_else(default_query_factory);
    let (query, messages) = factory(probe_options(project_path, options))?;
    // The CLI gets no prompt; its messages are not read, but must not back up.
    let drain = messages.map(|mut rx| tokio::spawn(async move { while rx.recv().await.is_some() {} }));
    let result = read_claude_project_inventory(query.as_ref(), &cancel, options).await;
    // The tree, MCP servers included, stays owned until it is gone.
    query.shutdown().await;
    if let Some(drain) = drain {
        drain.abort();
    }
    result
}

/// Commands arrive with init; servers are read until none is starting or the cap passes.
pub async fn read_claude_project_inventory(
    query: &dyn QueryRuntime,
    cancel: &CancellationToken,
    options: &ClaudeProjectDiscoveryOptions,
) -> Result<ClaudeProjectInventory, DiscoveryError> {
    let hints = ClaudeCommandHints::default();
    let init = bounded(query.initialization_result(), options.init_timeout.unwrap_or(INIT_TIMEOUT), "Claude Code did not start in time", cancel).await?;
    let settle_by = Instant::now() + options.settle.unwrap_or(SETTLE);
    let poll = options.poll.unwrap_or(POLL);
    let init_commands: Vec<Value> = init.get("commands").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut commands = map_claude_commands(&init_commands, &hints);
    const NO_SERVERS: &str = "Claude Code did not report its MCP servers in time";
    let remaining = |settle_by: Instant| settle_by.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
    let mut statuses = bounded(query.mcp_server_status(), remaining(settle_by), NO_SERVERS, cancel).await?;
    if starting(&statuses) {
        if let Some(on_update) = &options.on_update {
            on_update(&ClaudeProjectInventory { commands: commands.clone(), servers: map_claude_mcp_servers(&statuses) });
        }
        while starting(&statuses) && Instant::now() + poll < settle_by {
            pause(poll, cancel).await?;
            if let Ok(next) = bounded(query.mcp_server_status(), remaining(settle_by), NO_SERVERS, cancel).await {
                statuses = next;
            }
        }
    }
    // Plugins can add skills after init; the CLI keeps this list current.
    if let Ok(current) = query.supported_commands().await {
        commands = map_claude_commands(&current, &hints);
    }
    if cancel.is_cancelled() {
        return Err(DiscoveryError::Canceled);
    }
    Ok(ClaudeProjectInventory { commands, servers: map_claude_mcp_servers(&statuses) })
}

fn starting(statuses: &[Value]) -> bool {
    statuses.iter().any(|s| s.get("status").and_then(Value::as_str) == Some("pending"))
}

async fn bounded<T>(
    work: impl std::future::Future<Output = Result<T, QueryError>>,
    timeout: Duration,
    message: &'static str,
    cancel: &CancellationToken,
) -> Result<T, DiscoveryError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(DiscoveryError::Canceled),
        outcome = tokio::time::timeout(timeout, work) => match outcome {
            Ok(result) => Ok(result?),
            Err(_) => Err(DiscoveryError::Timeout(message)),
        },
    }
}

async fn pause(wait: Duration, cancel: &CancellationToken) -> Result<(), DiscoveryError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(DiscoveryError::Canceled),
        () = tokio::time::sleep(wait) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn capture() -> Value {
        serde_json::from_str(include_str!("../../../packages/adapter-claude-code/src/fixtures/inventory-claude-2.1.296.json")).unwrap()
    }

    struct Fake {
        answered: tokio::sync::Notify,
        init_done: AtomicBool,
        commands: Mutex<Vec<Value>>,
        status: Mutex<Vec<Value>>,
        status_reads: AtomicUsize,
        closed: AtomicBool,
    }

    impl Fake {
        fn new() -> Arc<Self> {
            let capture = capture();
            let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
            Arc::new(Self {
                answered: tokio::sync::Notify::new(),
                init_done: AtomicBool::new(false),
                commands: Mutex::new(list(&capture["initializationResult"]["commands"])),
                status: Mutex::new(list(&capture["mcpServerStatus"]["atInit"])),
                status_reads: AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            })
        }
        fn answer_init(&self) {
            self.init_done.store(true, Ordering::SeqCst);
            self.answered.notify_waiters();
        }
    }

    #[async_trait]
    impl QueryRuntime for Fake {
        async fn request(&self, _request: Value) -> Result<Value, QueryError> {
            Ok(Value::Null)
        }
        async fn initialization_result(&self) -> Result<Value, QueryError> {
            while !self.init_done.load(Ordering::SeqCst) {
                let notified = self.answered.notified();
                if self.init_done.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            Ok(json!({"commands": capture()["initializationResult"]["commands"]}))
        }
        fn latest_commands(&self) -> Option<Vec<Value>> {
            None
        }
        fn send_user(&self, _message: Value) {}
        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
        async fn mcp_server_status(&self) -> Result<Vec<Value>, QueryError> {
            self.status_reads.fetch_add(1, Ordering::SeqCst);
            Ok(self.status.lock().unwrap().clone())
        }
        async fn supported_commands(&self) -> Result<Vec<Value>, QueryError> {
            Ok(self.commands.lock().unwrap().clone())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reports_commands_at_init_then_the_servers_once_they_finish_starting() {
        let fake = Fake::new();
        let updates: Arc<Mutex<Vec<ClaudeProjectInventory>>> = Arc::default();
        let sink = updates.clone();
        let options = ClaudeProjectDiscoveryOptions {
            on_update: Some(Arc::new(move |inventory| sink.lock().unwrap().push(inventory.clone()))),
            ..Default::default()
        };
        let cancel = CancellationToken::new();
        let reading = {
            let (fake, cancel) = (fake.clone(), cancel.clone());
            tokio::spawn(async move { read_claude_project_inventory(fake.as_ref(), &cancel, &options).await })
        };
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert!(updates.lock().unwrap().is_empty());
        fake.answer_init();
        tokio::time::sleep(Duration::from_millis(1)).await;
        {
            let updates = updates.lock().unwrap();
            assert_eq!(updates.len(), 1);
            let names: Vec<&str> = updates[0].commands.iter().map(|c| c.name.as_str()).collect();
            assert!(names.contains(&"code-review"));
            // The app owns the model and the chat, so their commands stay out.
            assert!(!names.contains(&"model"));
            assert!(updates[0].servers.iter().any(|s| s.id.as_str() == "plugin:acme-docs:acme-docs"));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let capture = capture();
        *fake.status.lock().unwrap() = capture["mcpServerStatus"]["settled"].as_array().cloned().unwrap();
        fake.commands.lock().unwrap().push(json!({"name": "late-skill", "description": "Loaded by a plugin after init", "argumentHint": ""}));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let inventory = reading.await.unwrap().unwrap();
        assert!(inventory.commands.iter().any(|c| c.name.as_str() == "late-skill"));
        let reads = fake.status_reads.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(fake.status_reads.load(Ordering::SeqCst), reads);
    }

    #[tokio::test(start_paused = true)]
    async fn answers_at_once_when_no_server_is_starting() {
        let fake = Fake::new();
        *fake.status.lock().unwrap() = capture()["mcpServerStatus"]["settled"].as_array().cloned().unwrap();
        fake.answer_init();
        let inventory = read_claude_project_inventory(fake.as_ref(), &CancellationToken::new(), &Default::default()).await.unwrap();
        assert_eq!(fake.status_reads.load(Ordering::SeqCst), 1);
        assert_eq!(inventory.servers.len(), capture()["mcpServerStatus"]["settled"].as_array().unwrap().len());
    }

    #[tokio::test(start_paused = true)]
    async fn stops_waiting_for_a_server_that_never_starts_after_the_settle_cap() {
        let fake = Fake::new();
        fake.answer_init();
        let inventory = read_claude_project_inventory(fake.as_ref(), &CancellationToken::new(), &Default::default()).await.unwrap();
        assert!(!inventory.servers.is_empty());
        assert!(fake.status_reads.load(Ordering::SeqCst) <= 31);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_when_claude_does_not_answer_init_in_time() {
        let fake = Fake::new();
        let outcome = read_claude_project_inventory(fake.as_ref(), &CancellationToken::new(), &Default::default()).await;
        assert!(matches!(outcome, Err(DiscoveryError::Timeout(m)) if m.contains("did not start in time")));
        assert_eq!(fake.status_reads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn starts_claude_like_a_chat_in_the_project_and_closes_it_when_canceled() {
        let fake = Fake::new();
        let seen: Arc<Mutex<Vec<QueryOptions>>> = Arc::default();
        let factory: QueryFactory = {
            let (fake, seen) = (fake.clone(), seen.clone());
            Arc::new(move |options| {
                seen.lock().unwrap().push(options);
                Ok((fake.clone() as Arc<dyn QueryRuntime>, None))
            })
        };
        let cancel = CancellationToken::new();
        let options = ClaudeProjectDiscoveryOptions {
            cancel: Some(cancel.clone()),
            create_query: Some(factory),
            account_home: Some("/acc".into()),
            ..Default::default()
        };
        let discovering = tokio::spawn(async move { discover_claude_project("/work/project", &options).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
        assert!(matches!(discovering.await.unwrap(), Err(DiscoveryError::Canceled)));
        assert!(fake.closed.load(Ordering::SeqCst));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].cwd.as_deref(), Some(std::path::Path::new("/work/project")));
        assert_eq!(seen[0].setting_sources.as_deref(), Some(&["user".to_string(), "project".into(), "local".into()][..]));
        assert!(!seen[0].persist_session && seen[0].mcp_servers.is_none() && !seen[0].strict_mcp_config);
        assert_eq!(seen[0].env.as_ref().unwrap()["CLAUDE_CONFIG_DIR"], "/acc");
    }

    #[tokio::test]
    async fn does_not_start_claude_for_a_request_that_is_already_canceled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let factory: QueryFactory = Arc::new(|_| panic!("must not start"));
        let options = ClaudeProjectDiscoveryOptions { cancel: Some(cancel), create_query: Some(factory), ..Default::default() };
        assert!(discover_claude_project("/work/project", &options).await.is_err());
    }
}
