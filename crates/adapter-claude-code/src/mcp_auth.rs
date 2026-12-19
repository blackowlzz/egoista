//! Signing in to, out of, and removing Claude Code's MCP servers (port of `mcp-auth.ts`).
//! Errors are plain messages: they go to the user as they are.
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use egoista_proc::{CapturedCli, CaptureError, RunCliOptions, platform::Env, process_env, run_cli};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    account_home::{claude_account_environment, with_claude_account},
    cli_runtime::{QueryFactory, QueryOptions, QueryRuntime},
    inventory::is_claude_plugin_mcp_server,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeMcpOAuthResult {
    pub server_id: String,
    pub login_id: String,
    pub success: bool,
    pub error: Option<String>,
}

/// A running sign-in. Dropping it keeps waiting; call [`ClaudeMcpSignIn::stop`] to stop quietly.
#[derive(Debug, Clone)]
pub struct ClaudeMcpSignIn {
    pub login_id: String,
    pub auth_url: String,
    stop: CancellationToken,
}

impl ClaudeMcpSignIn {
    /// Stops waiting without reporting a result.
    pub fn stop(&self) {
        self.stop.cancel();
    }
}

pub struct SignInOptions {
    pub on_complete: Box<dyn Fn(ClaudeMcpOAuthResult) + Send + Sync>,
    pub redact: Arc<dyn Fn(&str) -> String + Send + Sync>,
    /// False once the process can no longer finish the sign-in.
    pub is_live: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl SignInOptions {
    /// No redaction, always live.
    pub fn new(on_complete: impl Fn(ClaudeMcpOAuthResult) + Send + Sync + 'static) -> Self {
        Self { on_complete: Box::new(on_complete), redact: Arc::new(str::to_owned), is_live: Arc::new(|| true) }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SignInTiming {
    pub timeout: Duration,
    pub poll: Duration,
}

impl Default for SignInTiming {
    fn default() -> Self {
        Self { timeout: Duration::from_secs(10 * 60), poll: Duration::from_secs(1) }
    }
}

const CLI_TIMEOUT: Duration = Duration::from_secs(30);

/// Starts Claude Code's own sign-in to one MCP server and reports when it ends.
///
/// Claude answers `mcp_authenticate` with a URL and waits for the browser's redirect on a
/// localhost port of its own; the server turns `connected` about a second after the redirect
/// arrives (captured from claude 2.1.336). A server that is connected stays so until then, so its
/// stored sign-in is cleared first, as `claude mcp login` does, and only the new connection counts.
pub async fn start_claude_mcp_sign_in(
    query: Arc<dyn QueryRuntime>,
    server_id: &str,
    options: SignInOptions,
) -> Result<ClaudeMcpSignIn, String> {
    start_claude_mcp_sign_in_with(query, server_id, options, SignInTiming::default()).await
}

pub async fn start_claude_mcp_sign_in_with(
    query: Arc<dyn QueryRuntime>,
    server_id: &str,
    options: SignInOptions,
    timing: SignInTiming,
) -> Result<ClaudeMcpSignIn, String> {
    let SignInOptions { on_complete, redact, is_live } = options;
    let failure = |error: &dyn std::fmt::Display| redact(&error.to_string());
    let statuses = query.mcp_server_status().await.map_err(|e| failure(&e))?;
    let Some(server) = statuses.iter().find(|s| s["name"] == server_id) else {
        return Err(format!("Claude Code has no MCP server named \"{server_id}\"."));
    };
    if server["config"]["type"] == "claudeai-proxy" {
        return Err(format!(
            "{server_id} is a claude.ai connector. Connect it on claude.ai; Claude Code chats that start afterwards load it."
        ));
    }
    if server["status"] == "connected" {
        query.mcp_clear_auth(server_id).await.map_err(|e| failure(&e))?;
    }
    let answer = query.mcp_authenticate(server_id).await.map_err(|e| failure(&e))?;
    let auth_url = match answer.as_ref().and_then(|a| a.auth_url.clone()).filter(|u| !u.is_empty()) {
        Some(url) => url,
        // Claude answers this when it signed in without the user, from a stored token.
        None => {
            return Err(if answer.as_ref().and_then(|a| a.requires_user_action) == Some(false) {
                format!("Claude Code already holds a sign-in for {server_id}.")
            } else {
                format!("Claude Code did not start a sign-in for {server_id}.")
            });
        }
    };
    let login_id = uuid::Uuid::new_v4().to_string();
    let stop = CancellationToken::new();
    let id = server_id.to_owned();
    let task = (login_id.clone(), stop.clone());
    tokio::spawn(async move {
        let (login_id, stop) = task;
        let deadline = tokio::time::Instant::now() + timing.timeout;
        let finish = |success: bool, error: Option<&str>| {
            if stop.is_cancelled() {
                return;
            }
            stop.cancel();
            on_complete(ClaudeMcpOAuthResult {
                server_id: id.clone(),
                login_id: login_id.clone(),
                success,
                error: error.map(str::to_owned),
            });
        };
        const STOPPED: &str = "Claude Code stopped before the MCP sign-in finished.";
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(timing.poll) => {}
            }
            if !is_live() {
                return finish(false, Some(STOPPED));
            }
            let statuses = tokio::select! {
                () = stop.cancelled() => return,
                statuses = query.mcp_server_status() => statuses,
            };
            let Ok(statuses) = statuses else { return finish(false, Some(STOPPED)) };
            if stop.is_cancelled() {
                return;
            }
            match statuses.iter().find(|s| s["name"] == id.as_str()) {
                None => return finish(false, Some(&format!("{id} is no longer configured in Claude Code."))),
                Some(status) if status["status"] == "connected" => return finish(true, None),
                Some(_) if tokio::time::Instant::now() >= deadline => {
                    return finish(false, Some("MCP sign-in timed out."));
                }
                Some(_) => {}
            }
        }
    });
    Ok(ClaudeMcpSignIn { login_id, auth_url, stop })
}

/// How `claude mcp ...` is run; tests substitute it.
pub type RunClaude =
    Arc<dyn Fn(Vec<String>, Duration, RunCliOptions) -> Pin<Box<dyn Future<Output = Result<CapturedCli, CaptureError>> + Send>> + Send + Sync>;

pub(crate) fn default_run() -> RunClaude {
    Arc::new(|args, limit, options| Box::pin(async move { run_cli("claude", &args, limit, options).await }))
}

#[derive(Clone, Default)]
pub struct ClaudeMcpControlOptions {
    /// Act on the account in this config folder. Absent: the default account.
    pub account_home: Option<String>,
    pub environment: Option<Env>,
    pub run: Option<RunClaude>,
}

/// `claude mcp logout <name>` clears the stored sign-in. It runs in the project, which decides
/// the project and local servers.
pub async fn sign_out_claude_mcp_server(
    project_path: &Path,
    server_id: &str,
    options: &ClaudeMcpControlOptions,
) -> Result<(), String> {
    run_claude_mcp(vec!["logout".into(), server_id.into()], project_path, options, &format!("sign out of {server_id}")).await
}

/// Removes an inherited Claude Code MCP server.
///
/// User, project (`.mcp.json`) and local servers are removed with `claude mcp remove <name>`.
/// Plugin-bundled servers (`plugin:<plugin>:<name>`) live in the plugin's own manifest, so adding
/// `{ serverName }` to `deniedMcpServers` in `<CLAUDE_CONFIG_DIR>/settings.json` suppresses that
/// server across every project without disturbing the plugin's other servers or skills.
pub async fn remove_claude_mcp_server(
    project_path: &Path,
    server_id: &str,
    options: &ClaudeMcpControlOptions,
) -> Result<(), String> {
    if is_claude_plugin_mcp_server(server_id) {
        return deny_claude_mcp_server(server_id, options).await;
    }
    run_claude_mcp(vec!["remove".into(), server_id.into()], project_path, options, &format!("remove {server_id}")).await
}

async fn run_claude_mcp(
    args: Vec<String>,
    project_path: &Path,
    options: &ClaudeMcpControlOptions,
    action: &str,
) -> Result<(), String> {
    let run = options.run.clone().unwrap_or_else(default_run);
    let run_options = RunCliOptions {
        cwd: Some(project_path.to_path_buf()),
        env: claude_account_environment(options.account_home.as_deref()),
    };
    let mut full = vec!["mcp".to_owned()];
    full.extend(args);
    let result = run(full, CLI_TIMEOUT, run_options).await.map_err(|e| e.to_string())?;
    if result.code == Some(0) {
        return Ok(());
    }
    let reason = result.stderr.trim().lines().next().unwrap_or("").trim();
    Err(if reason.is_empty() { format!("Claude Code could not {action}.") } else { reason.to_owned() })
}

fn settings_locks() -> &'static Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> {
    static LOCKS: std::sync::OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = std::sync::OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

fn claude_settings_path(options: &ClaudeMcpControlOptions) -> PathBuf {
    let config_dir = match &options.account_home {
        Some(home) => PathBuf::from(home),
        None => {
            let env = options.environment.clone().unwrap_or_else(process_env);
            env.get("CLAUDE_CONFIG_DIR")
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".claude"))
        }
    };
    config_dir.join("settings.json")
}

/// Follows a symlinked settings file so the write keeps the link.
async fn resolve_settings_target(settings: &Path) -> Result<(PathBuf, Option<std::fs::Permissions>), String> {
    match tokio::fs::symlink_metadata(settings).await {
        Ok(info) if info.file_type().is_symlink() => {
            let resolved = tokio::fs::canonicalize(settings).await.map_err(|e| e.to_string())?;
            let target = tokio::fs::metadata(&resolved).await.map_err(|e| e.to_string())?;
            Ok((resolved, Some(target.permissions())))
        }
        Ok(info) => Ok((settings.to_path_buf(), Some(info.permissions()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((settings.to_path_buf(), None)),
        Err(e) => Err(e.to_string()),
    }
}

fn parse_claude_settings(raw: Option<&str>, target: &Path) -> Result<Value, String> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else { return Ok(json!({})) };
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|_| format!("Claude Code's settings.json at {} is not valid JSON.", target.display()))?;
    if !parsed.is_object() {
        return Err(format!("Claude Code's settings.json at {} is not a JSON object.", target.display()));
    }
    if parsed.get("deniedMcpServers").is_some_and(|d| !d.is_array()) {
        return Err(format!("Claude Code's settings.json at {} has an invalid deniedMcpServers value.", target.display()));
    }
    Ok(parsed)
}

async fn deny_claude_mcp_server(server_id: &str, options: &ClaudeMcpControlOptions) -> Result<(), String> {
    let settings_path = claude_settings_path(options);
    let lock = settings_locks().lock().unwrap().entry(settings_path.clone()).or_default().clone();
    let _guard = lock.lock().await;
    let (target, permissions) = resolve_settings_target(&settings_path).await?;
    let raw = match tokio::fs::read_to_string(&target).await {
        Ok(raw) => Some(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };
    let mut settings = parse_claude_settings(raw.as_deref(), &target)?;
    let mut denied = settings.get("deniedMcpServers").and_then(Value::as_array).cloned().unwrap_or_default();
    if denied.iter().any(|entry| entry["serverName"] == server_id) {
        return Ok(());
    }
    denied.push(json!({ "serverName": server_id }));
    settings["deniedMcpServers"] = Value::Array(denied);

    let directory = target.parent().unwrap_or_else(|| Path::new("."));
    tokio::fs::create_dir_all(directory).await.map_err(|e| e.to_string())?;
    let temporary = directory.join(format!(".settings.{}.{}.tmp", std::process::id(), uuid::Uuid::new_v4()));
    let body = format!("{}\n", serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?);
    let written = async {
        tokio::fs::write(&temporary, body).await?;
        if let Some(permissions) = permissions {
            tokio::fs::set_permissions(&temporary, permissions).await?;
        }
        tokio::fs::rename(&temporary, &target).await
    }
    .await;
    if let Err(error) = written {
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(error.to_string());
    }
    Ok(())
}

#[derive(Clone)]
pub struct ClaudeProjectSignInOptions {
    pub control: ClaudeMcpControlOptions,
    pub on_complete: Arc<dyn Fn(ClaudeMcpOAuthResult) + Send + Sync>,
    pub timing: SignInTiming,
}

/// A project sign-in; [`ProjectMcpSignIn::cancel`] stops it and the process behind it.
pub struct ProjectMcpSignIn {
    pub login_id: String,
    pub auth_url: String,
    sign_in: ClaudeMcpSignIn,
    closer: Arc<Closer>,
}

impl ProjectMcpSignIn {
    pub async fn cancel(&self) {
        self.sign_in.stop();
        self.closer.close().await;
    }
}

struct Closer {
    query: Arc<dyn QueryRuntime>,
    closing: AtomicBool,
    drain: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Closer {
    async fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(drain) = self.drain.lock().unwrap().take() {
            drain.abort();
        }
        self.query.shutdown().await;
    }
}

/// Signs in to a project's MCP server when no chat of the project runs: starts Claude Code there
/// without a prompt, as discovery does, and keeps it until the sign-in ends, because Claude itself
/// waits for the browser's redirect. Nothing is sent, so nothing is billed.
pub async fn start_claude_project_mcp_sign_in(
    factory: &QueryFactory,
    project_path: &Path,
    server_id: &str,
    options: ClaudeProjectSignInOptions,
) -> Result<ProjectMcpSignIn, String> {
    let base = options.control.environment.clone().unwrap_or_else(process_env);
    let (query, messages) = factory(QueryOptions {
        cwd: Some(project_path.to_path_buf()),
        env: Some(with_claude_account(base, options.control.account_home.as_deref())),
        // The same settings a chat in this project loads, so the same servers.
        setting_sources: Some(vec!["user".into(), "project".into(), "local".into()]),
        persist_session: false,
        permission_mode: Some("default".into()),
        ..Default::default()
    })
    .map_err(|e| e.to_string())?;
    // The CLI writes its messages somewhere; nothing here reads them.
    let drain = messages.map(|mut stream| {
        tokio::spawn(async move { while stream.recv().await.is_some() {} })
    });
    let closer = Arc::new(Closer { query: query.clone(), closing: AtomicBool::new(false), drain: Mutex::new(drain) });
    let on_complete = options.on_complete.clone();
    let finished = closer.clone();
    let live = closer.clone();
    let mut sign_in_options = SignInOptions::new(move |result| {
        let (finished, on_complete) = (finished.clone(), on_complete.clone());
        tokio::spawn(async move {
            finished.close().await;
            on_complete(result);
        });
    });
    sign_in_options.is_live = Arc::new(move || !live.closing.load(Ordering::SeqCst));
    match start_claude_mcp_sign_in_with(query, server_id, sign_in_options, options.timing).await {
        Ok(sign_in) => Ok(ProjectMcpSignIn { login_id: sign_in.login_id.clone(), auth_url: sign_in.auth_url.clone(), sign_in, closer }),
        Err(error) => {
            closer.close().await;
            Err(error)
        }
    }
}


#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::cli_runtime::QueryError;

    /// Answers the way claude 2.1.336 answered the captured sign-in.
    struct Fake {
        status: Mutex<String>,
        config: Value,
        calls: Mutex<Vec<String>>,
        authenticate: Mutex<Option<Result<Value, QueryError>>>,
    }

    impl Fake {
        fn new(status: &str, config: Value) -> Arc<Self> {
            Arc::new(Self {
                status: Mutex::new(status.into()),
                config,
                calls: Mutex::new(vec![]),
                authenticate: Mutex::new(None),
            })
        }
        fn http(status: &str) -> Arc<Self> {
            Self::new(status, json!({"type": "http", "url": "https://docs.test/mcp"}))
        }
        fn set(&self, status: &str) {
            *self.status.lock().unwrap() = status.into();
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl QueryRuntime for Fake {
        async fn request(&self, request: Value) -> Result<Value, QueryError> {
            let name = request["serverName"].as_str().unwrap_or("").to_owned();
            match request["subtype"].as_str() {
                Some("mcp_status") => Ok(json!({"mcpServers": [
                    {"name": "docs", "status": *self.status.lock().unwrap(), "scope": "user", "config": self.config}
                ]})),
                Some("mcp_clear_auth") => {
                    self.calls.lock().unwrap().push(format!("clear:{name}"));
                    self.set("needs-auth");
                    Ok(json!({}))
                }
                Some("mcp_authenticate") => {
                    self.calls.lock().unwrap().push(format!("authenticate:{name}"));
                    self.authenticate.lock().unwrap().take().unwrap_or_else(|| {
                        Ok(json!({"authUrl": "https://auth.test/authorize?state=1", "requiresUserAction": true, "callbackExpected": true}))
                    })
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        async fn initialization_result(&self) -> Result<Value, QueryError> {
            Ok(json!({}))
        }
        fn latest_commands(&self) -> Option<Vec<Value>> {
            None
        }
        fn send_user(&self, _: Value) {}
        fn close(&self) {}
    }

    fn collector() -> (Arc<Mutex<Vec<ClaudeMcpOAuthResult>>>, SignInOptions) {
        let results = Arc::new(Mutex::new(Vec::new()));
        let sink = results.clone();
        (results, SignInOptions::new(move |r| sink.lock().unwrap().push(r)))
    }

    fn timing(poll: u64, timeout: u64) -> SignInTiming {
        SignInTiming { timeout: Duration::from_millis(timeout), poll: Duration::from_millis(poll) }
    }

    /// Advances in 50 ms steps so a task that re-arms its sleep sees each tick.
    async fn advance(ms: u64) {
        for _ in 0..ms.div_ceil(50) {
            tokio::time::advance(Duration::from_millis(50)).await;
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reports_success_once_the_server_connects_after_the_redirect() {
        let fake = Fake::http("needs-auth");
        let (results, options) = collector();
        let sign_in = start_claude_mcp_sign_in_with(fake.clone(), "docs", options, timing(100, 600_000)).await.unwrap();
        assert_eq!(sign_in.auth_url, "https://auth.test/authorize?state=1");
        assert_eq!(fake.calls(), ["authenticate:docs"]);
        advance(250).await;
        assert!(results.lock().unwrap().is_empty());
        fake.set("connected");
        advance(100).await;
        assert_eq!(
            *results.lock().unwrap(),
            [ClaudeMcpOAuthResult { server_id: "docs".into(), login_id: sign_in.login_id, success: true, error: None }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn clears_a_connected_server_first_so_only_the_new_connection_counts() {
        let fake = Fake::http("connected");
        let (results, options) = collector();
        start_claude_mcp_sign_in_with(fake.clone(), "docs", options, timing(100, 600_000)).await.unwrap();
        assert_eq!(fake.calls(), ["clear:docs", "authenticate:docs"]);
        advance(300).await;
        assert!(results.lock().unwrap().is_empty());
        fake.set("connected");
        advance(100).await;
        assert_eq!(results.lock().unwrap().iter().map(|r| r.success).collect::<Vec<_>>(), [true]);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_the_time_limit_and_when_the_process_stops() {
        let (timed_out, options) = collector();
        start_claude_mcp_sign_in_with(Fake::http("needs-auth"), "docs", options, timing(100, 250)).await.unwrap();
        advance(400).await;
        let got: Vec<_> = timed_out.lock().unwrap().iter().map(|r| (r.success, r.error.clone())).collect();
        assert_eq!(got, [(false, Some("MCP sign-in timed out.".to_owned()))]);

        let live = Arc::new(AtomicBool::new(true));
        let (stopped, mut options) = collector();
        let flag = live.clone();
        options.is_live = Arc::new(move || flag.load(Ordering::SeqCst));
        start_claude_mcp_sign_in_with(Fake::http("needs-auth"), "docs", options, timing(100, 600_000)).await.unwrap();
        live.store(false, Ordering::SeqCst);
        advance(200).await;
        let got: Vec<_> = stopped.lock().unwrap().iter().map(|r| (r.success, r.error.clone())).collect();
        assert_eq!(got, [(false, Some("Claude Code stopped before the MCP sign-in finished.".to_owned()))]);
    }

    #[tokio::test(start_paused = true)]
    async fn reports_nothing_after_it_was_stopped() {
        let fake = Fake::http("needs-auth");
        let (results, options) = collector();
        let sign_in = start_claude_mcp_sign_in_with(fake.clone(), "docs", options, timing(100, 600_000)).await.unwrap();
        sign_in.stop();
        fake.set("connected");
        advance(500).await;
        assert!(results.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refuses_what_it_cannot_finish() {
        let (_, options) = collector();
        let error = start_claude_mcp_sign_in(Fake::http("needs-auth"), "other", options).await.unwrap_err();
        assert_eq!(error, "Claude Code has no MCP server named \"other\".");

        let connector = Fake::new("needs-auth", json!({"type": "claudeai-proxy", "url": "https://proxy.test/x", "id": "mcpsrv_1"}));
        let (_, options) = collector();
        let error = start_claude_mcp_sign_in(connector.clone(), "docs", options).await.unwrap_err();
        assert!(error.contains("is a claude.ai connector"));
        assert!(connector.calls().is_empty());

        let silent = Fake::http("needs-auth");
        *silent.authenticate.lock().unwrap() = Some(Ok(json!({"requiresUserAction": false, "callbackExpected": false})));
        let (results, options) = collector();
        let error = start_claude_mcp_sign_in(silent, "docs", options).await.unwrap_err();
        assert!(error.contains("already holds a sign-in"));
        assert!(results.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn redacts_what_claude_says_when_it_refuses() {
        let fake = Fake::http("needs-auth");
        *fake.authenticate.lock().unwrap() = Some(Err(QueryError::Control("token sk-secret rejected".into())));
        let (_, mut options) = collector();
        options.redact = Arc::new(|t| t.replace("sk-secret", "[REDACTED]"));
        let error = start_claude_mcp_sign_in(fake, "docs", options).await.unwrap_err();
        assert_eq!(error, "token [REDACTED] rejected");
    }

    type Recorded = Arc<Mutex<Vec<(Vec<String>, RunCliOptions)>>>;

    fn recorder(code: i32, stderr: &str) -> (Recorded, RunClaude) {
        let recorded: Recorded = Arc::default();
        let sink = recorded.clone();
        let stderr = stderr.to_owned();
        let run: RunClaude = Arc::new(move |args, _limit, options| {
            sink.lock().unwrap().push((args, options));
            let stderr = stderr.clone();
            Box::pin(async move { Ok(CapturedCli { code: Some(code), stderr, ..Default::default() }) })
        });
        (recorded, run)
    }

    #[tokio::test]
    async fn runs_logout_and_remove_in_the_project_with_the_account_folder_when_given() {
        let (recorded, run) = recorder(0, "");
        let plain = ClaudeMcpControlOptions { run: Some(run.clone()), ..Default::default() };
        sign_out_claude_mcp_server(Path::new("/repo"), "docs", &plain).await.unwrap();
        let work = ClaudeMcpControlOptions { run: Some(run), account_home: Some("/accounts/work".into()), ..Default::default() };
        remove_claude_mcp_server(Path::new("/repo"), "docs", &work).await.unwrap();
        let calls = recorded.lock().unwrap();
        assert_eq!(calls[0].0, ["mcp", "logout", "docs"]);
        assert_eq!(calls[0].1.cwd.as_deref(), Some(Path::new("/repo")));
        assert!(calls[0].1.env.is_empty());
        assert_eq!(calls[1].0, ["mcp", "remove", "docs"]);
        assert_eq!(calls[1].1.env.get("CLAUDE_CONFIG_DIR").map(String::as_str), Some("/accounts/work"));
    }

    #[tokio::test]
    async fn passes_claudes_own_reason_for_a_refusal() {
        let (_, run) = recorder(1, "No MCP server named \"nope\". Configured servers: docs\n");
        let options = ClaudeMcpControlOptions { run: Some(run), ..Default::default() };
        let error = sign_out_claude_mcp_server(Path::new("/repo"), "nope", &options).await.unwrap_err();
        assert_eq!(error, "No MCP server named \"nope\". Configured servers: docs");
        let (_, run) = recorder(1, "");
        let options = ClaudeMcpControlOptions { run: Some(run), ..Default::default() };
        let error = remove_claude_mcp_server(Path::new("/repo"), "nope", &options).await.unwrap_err();
        assert_eq!(error, "Claude Code could not remove nope.");
    }

    fn denied(dir: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn denies_plugin_servers_in_settings_without_touching_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            json!({"model": "opus", "deniedMcpServers": [{"serverUrl": "https://mcp.slack.com/*"}]}).to_string(),
        )
        .unwrap();
        let (recorded, run) = recorder(0, "");
        let options = ClaudeMcpControlOptions { account_home: Some(dir.path().to_string_lossy().into()), run: Some(run), ..Default::default() };
        let repo = Path::new("/repo");
        let (a, b, c) = tokio::join!(
            remove_claude_mcp_server(repo, "plugin:finance:snowflake", &options),
            remove_claude_mcp_server(repo, "plugin:finance:google calendar", &options),
            remove_claude_mcp_server(repo, "plugin:finance:snowflake", &options),
        );
        a.unwrap();
        b.unwrap();
        c.unwrap();
        assert!(recorded.lock().unwrap().is_empty());
        let written = denied(dir.path());
        assert_eq!(written["model"], "opus");
        assert_eq!(
            written["deniedMcpServers"],
            json!([
                {"serverUrl": "https://mcp.slack.com/*"},
                {"serverName": "plugin:finance:snowflake"},
                {"serverName": "plugin:finance:google calendar"},
            ])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn creates_settings_via_the_config_dir_variable_and_keeps_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("claude-config");
        let options = ClaudeMcpControlOptions {
            environment: Some(Env::from([("CLAUDE_CONFIG_DIR".to_owned(), config.to_string_lossy().into_owned())])),
            ..Default::default()
        };
        remove_claude_mcp_server(Path::new("/repo"), "plugin:finance:gmail", &options).await.unwrap();
        assert_eq!(denied(&config), json!({"deniedMcpServers": [{"serverName": "plugin:finance:gmail"}]}));

        let link_dir = dir.path().join("linked-config");
        let real = dir.path().join("real-settings.json");
        std::fs::write(&real, "{}\n").unwrap();
        std::fs::create_dir_all(&link_dir).unwrap();
        let link = link_dir.join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let options = ClaudeMcpControlOptions { account_home: Some(link_dir.to_string_lossy().into()), ..Default::default() };
        remove_claude_mcp_server(Path::new("/repo"), "plugin:finance:databricks", &options).await.unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(written, json!({"deniedMcpServers": [{"serverName": "plugin:finance:databricks"}]}));
    }

    #[tokio::test]
    async fn refuses_to_overwrite_invalid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let options = ClaudeMcpControlOptions { account_home: Some(dir.path().to_string_lossy().into()), ..Default::default() };
        std::fs::write(&settings, "{not valid json").unwrap();
        let error = remove_claude_mcp_server(Path::new("/repo"), "plugin:finance:snowflake", &options).await.unwrap_err();
        assert!(error.contains("not valid JSON"));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{not valid json");
        std::fs::write(&settings, json!({"deniedMcpServers": "snowflake"}).to_string()).unwrap();
        let error = remove_claude_mcp_server(Path::new("/repo"), "plugin:finance:snowflake", &options).await.unwrap_err();
        assert!(error.contains("invalid deniedMcpServers"));
    }
}
