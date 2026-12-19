//! The host and its sessions: one session per window, each with its own terminals and watches,
//! answering the window's messages (index.ts `serve`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::background::BackgroundStore;
use crate::git::Git;
use crate::github::{SignInStop, SignIns};
use crate::panel::Change;
use crate::profile::ProfileStore;
use crate::sim_input::{SimInput, SimInputs};
use crate::simulator::{SimAction, Simulators};
use crate::terminal::{TerminalConfig, Terminals};
use crate::tools::{SystemTools, Toolbox};
use crate::{HostError, HostHandler, Push, Result, checks, connect, github, panel, ports, projects, seat};

/// How the host is set up.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// The app's data folder for the profile and background picture (`HARNESS_HOST_DATA_DIR`);
    /// None: kept in memory only.
    pub data_dir: Option<PathBuf>,
    /// The iOS Simulator input helper (`sim-input`), shipped beside the app on macOS.
    pub sim_input_helper: Option<PathBuf>,
    pub terminal: TerminalConfig,
    /// Messages a window may fall behind by before the host waits for it.
    pub push_bound: usize,
    /// How long a shutdown waits for every session's terminals.
    pub shutdown_deadline: Duration,
}

impl Default for HostConfig {
    fn default() -> Self {
        HostConfig {
            data_dir: std::env::var_os("HARNESS_HOST_DATA_DIR").map(PathBuf::from),
            sim_input_helper: None,
            terminal: TerminalConfig::default(),
            push_bound: 256,
            // The shutdown schedule's last step ends at 2.3 s.
            shutdown_deadline: Duration::from_millis(2_500),
        }
    }
}

/// The host: what its windows share.
pub struct Host {
    config: HostConfig,
    git: Git,
    tools: Arc<dyn Toolbox>,
    profile: ProfileStore,
    background: BackgroundStore,
    simulators: Arc<Simulators>,
    sign_ins: Arc<SignIns>,
    sessions: StdMutex<Vec<Weak<Session>>>,
}

impl Host {
    pub fn new(config: HostConfig) -> Arc<Self> {
        Host::with(config, Git::system(), Arc::new(SystemTools::new()))
    }

    /// A host with its git and tools handed in.
    pub fn with(config: HostConfig, git: Git, tools: Arc<dyn Toolbox>) -> Arc<Self> {
        Arc::new(Host {
            profile: ProfileStore::new(config.data_dir.clone()),
            background: BackgroundStore::new(config.data_dir.clone()),
            config,
            git,
            tools,
            simulators: Simulators::new(),
            sign_ins: SignIns::new(),
            sessions: StdMutex::new(Vec::new()),
        })
    }

    /// Serves a window: its session, and the channel the host's own messages arrive on, the
    /// first being `ready`.
    pub fn serve(self: &Arc<Self>) -> (Arc<Session>, mpsc::Receiver<Value>) {
        let (push, rx) = Push::channel(self.config.push_bound);
        let terminals = Terminals::new(self.config.terminal.clone(), push.clone());
        let ready = json!({
            "type": "ready",
            "platform": crate::platform(),
            "shell": terminals.shell().to_string_lossy(),
        });
        let session = Arc::new(Session {
            host: self.clone(),
            inputs: SimInputs::new(self.config.sim_input_helper.clone(), push.clone()),
            push,
            terminals,
            state: StdMutex::new(State::default()),
        });
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions.retain(|s| s.strong_count() > 0);
            sessions.push(Arc::downgrade(&session));
        }
        // The channel is new and empty: `ready` always fits.
        let _ = session.push.tx_try(ready);
        (session, rx)
    }

    /// The app is quitting: every window's terminals and helpers end, under one deadline.
    pub async fn shutdown(&self) {
        let sessions: Vec<Arc<Session>> =
            self.sessions.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(Weak::upgrade).collect();
        let all = async {
            let mut ends = Vec::new();
            for session in sessions {
                ends.push(tokio::spawn(async move { session.end(true).await }));
            }
            for end in ends {
                let _ = end.await;
            }
        };
        if tokio::time::timeout(self.config.shutdown_deadline, all).await.is_err() {
            tracing::warn!("[host] shutdown ran out of time");
        }
    }

    pub fn profile(&self) -> &ProfileStore {
        &self.profile
    }

    pub fn background(&self) -> &BackgroundStore {
        &self.background
    }
}

#[derive(Default)]
struct State {
    sim_watch: Option<oneshot::Sender<()>>,
    recording: HashSet<String>,
    sign_in: Option<SignInStop>,
    profile_watch: Option<JoinHandle<()>>,
    background_watch: Option<JoinHandle<()>>,
    closed: bool,
}

/// One window's view of the host.
pub struct Session {
    host: Arc<Host>,
    push: Push,
    terminals: Terminals,
    inputs: Arc<SimInputs>,
    state: StdMutex<State>,
}

impl Push {
    fn tx_try(&self, message: Value) -> bool {
        self.tx.try_send(message).is_ok()
    }
}

fn field<'a>(params: &'a Value, key: &str) -> Option<&'a Value> {
    params.get(key).filter(|v| !v.is_null())
}

fn text(params: &Value, key: &str) -> Result<String> {
    field(params, key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| HostError::BadParams(format!("`{key}` must be a string")))
}

/// `String(value)` for what the window sends: a string, or nothing.
fn loose(params: &Value, key: &str) -> String {
    match field(params, key) {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// `Number(value)`: NaN when it isn't one.
fn number(params: &Value, key: &str) -> f64 {
    match field(params, key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

fn size(params: &Value, key: &str) -> Result<u16> {
    let n = number(params, key);
    if n.is_finite() && n >= 0.0 {
        Ok(n.min(f64::from(u16::MAX)) as u16)
    } else {
        Err(HostError::BadParams(format!("`{key}` must be a number")))
    }
}

/// A host message: `{ type, ...head, ...body }`.
fn message(kind: &str, head: Value, body: impl Serialize) -> Value {
    let mut out = Map::new();
    out.insert("type".to_owned(), Value::String(kind.to_owned()));
    if let Value::Object(head) = head {
        out.extend(head);
    }
    if let Ok(Value::Object(body)) = serde_json::to_value(body) {
        out.extend(body);
    }
    Value::Object(out)
}

/// `{ ok, error? }` from an error or none.
fn outcome(error: Option<String>) -> Value {
    match error {
        Some(error) => json!({ "ok": false, "error": error }),
        None => json!({ "ok": true }),
    }
}

/// A folder the window may name for Claude Code: a string, empty or an existing folder.
fn claude_cwd(params: &Value) -> Option<String> {
    let cwd = params.get("cwd")?.as_str()?;
    (cwd.is_empty() || crate::is_folder(cwd)).then(|| cwd.to_owned())
}

impl Session {
    pub fn push(&self) -> &Push {
        &self.push
    }

    pub fn terminals(&self) -> &Terminals {
        &self.terminals
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Answers one window message, sending the answer (if any) on the push channel, as the
    /// window port did. Failures are logged; one bad message never takes the session down.
    pub async fn deliver(&self, message: Value) {
        let Some(kind) = message.get("type").and_then(Value::as_str).map(str::to_owned) else {
            tracing::warn!("[host] message without a type");
            return;
        };
        match self.handle(&kind, message).await {
            Ok(Value::Null) => {}
            Ok(answer) => self.push.send(answer).await,
            Err(error) => tracing::warn!("[host] {kind} failed: {error}"),
        }
    }

    /// The window closed or reloaded: its terminals go with it, once their shells are gone.
    pub async fn close(&self) {
        self.end(false).await;
    }

    async fn end(&self, shutdown: bool) {
        let (recording, sign_in) = {
            let mut state = self.state();
            if state.closed && !shutdown {
                return;
            }
            state.closed = true;
            state.sim_watch.take();
            if let Some(watch) = state.profile_watch.take() {
                watch.abort();
            }
            if let Some(watch) = state.background_watch.take() {
                watch.abort();
            }
            (std::mem::take(&mut state.recording), state.sign_in.take())
        };
        self.push.close();
        self.inputs.close();
        if let Some(stop) = sign_in {
            stop.stop();
        }
        for udid in recording {
            let simulators = self.host.simulators.clone();
            tokio::spawn(async move { simulators.stop_recording(&udid).await });
        }
        if shutdown {
            self.terminals.close_all().await;
        } else {
            let closes: Vec<_> = self.terminals.ids().iter().filter_map(|id| self.terminals.close(id)).collect();
            for close in closes {
                let _ = close.await;
            }
        }
    }

    fn watch_profile(&self) {
        let mut state = self.state();
        if state.profile_watch.is_some() {
            return;
        }
        let mut watch = self.host.profile.watch();
        let push = self.push.clone();
        state.profile_watch = Some(tokio::spawn(async move {
            loop {
                let profile = watch.borrow_and_update().clone();
                push.send(json!({ "type": "profile.state", "profile": profile })).await;
                if watch.changed().await.is_err() {
                    return;
                }
            }
        }));
    }

    fn watch_background(&self) {
        let mut state = self.state();
        if state.background_watch.is_some() {
            return;
        }
        let mut watch = self.host.background.watch();
        let push = self.push.clone();
        state.background_watch = Some(tokio::spawn(async move {
            loop {
                let picture = watch.borrow_and_update().clone();
                let mut message = json!({ "type": "background.state" });
                if let Some(picture) = picture {
                    message["picture"] = Value::String(picture);
                }
                push.send(message).await;
                if watch.changed().await.is_err() {
                    return;
                }
            }
        }));
    }

    fn sign_in(&self) {
        let push = self.push.clone();
        let stop = self.host.sign_ins.start(self.host.tools.clone(), move |step| {
            let push = push.clone();
            Box::pin(async move { push.send(message("github.signin", Value::Null, step)).await })
        });
        if let Some(before) = self.state().sign_in.replace(stop) {
            before.stop();
        }
    }
}

#[async_trait]
impl HostHandler for Session {
    async fn handle(&self, method: &str, params: Value) -> Result<Value> {
        let host = &self.host;
        let git = &host.git;
        let id = || text(&params, "id");
        Ok(match method {
            "pty.open" => {
                let cwd = field(&params, "cwd").and_then(Value::as_str);
                self.terminals.open(&id()?, size(&params, "cols")?, size(&params, "rows")?, cwd)?;
                Value::Null
            }
            "pty.input" => {
                self.terminals.write(&id()?, &text(&params, "data")?).await;
                Value::Null
            }
            "pty.resize" => {
                self.terminals.resize(&id()?, size(&params, "cols")?, size(&params, "rows")?);
                Value::Null
            }
            "pty.close" => {
                self.terminals.close(&id()?);
                Value::Null
            }
            "git.read" => {
                let path = text(&params, "path")?;
                let info = panel::read_git(git, Path::new(&path)).await;
                message("git.info", json!({ "id": id()?, "path": path, "display": panel::display(&path) }), info)
            }
            "fs.list" => {
                let path = text(&params, "path")?;
                let listing = panel::list_folder(git, Path::new(&path)).await;
                message("fs.entries", json!({ "id": id()?, "path": path }), listing)
            }
            "fs.files" => {
                let path = text(&params, "path")?;
                let all = panel::list_all_files(git, Path::new(&path)).await;
                message("fs.all", json!({ "id": id()?, "path": path }), all)
            }
            "fs.read" => {
                let path = text(&params, "path")?;
                let file = panel::read_for_view(Path::new(&path)).await;
                message("fs.file", json!({ "id": id()?, "path": path }), file)
            }
            "fs.write" => {
                let mtime = field(&params, "mtime").and_then(Value::as_f64);
                let done = panel::write_text(Path::new(&text(&params, "path")?), &text(&params, "text")?, mtime).await;
                message("fs.done", json!({ "id": id()? }), done)
            }
            "fs.create" => {
                let dir = field(&params, "dir").and_then(Value::as_bool).unwrap_or(false);
                let done = panel::create_entry(Path::new(&text(&params, "path")?), dir).await;
                message("fs.done", json!({ "id": id()? }), done)
            }
            "fs.rename" => {
                let done = panel::rename_entry(Path::new(&text(&params, "from")?), Path::new(&text(&params, "to")?)).await;
                message("fs.done", json!({ "id": id()? }), done)
            }
            "fs.copy" => {
                let done = panel::copy_entry(Path::new(&text(&params, "from")?), Path::new(&text(&params, "to")?)).await;
                message("fs.done", json!({ "id": id()? }), done)
            }
            "git.status" => {
                let changes = panel::read_changes(git, Path::new(&text(&params, "path")?)).await;
                message("git.changes", json!({ "id": id()? }), changes)
            }
            "git.init" => {
                let done = panel::start_repository(git, Path::new(&text(&params, "path")?)).await;
                message("fs.done", json!({ "id": id()? }), done)
            }
            "git.diff" => {
                let change: Change = serde_json::from_value(params.get("change").cloned().unwrap_or(Value::Null))
                    .map_err(|e| HostError::BadParams(format!("`change`: {e}")))?;
                let patch = panel::read_patch(git, Path::new(&text(&params, "root")?), &change).await;
                message("git.patch", json!({ "id": id()? }), patch)
            }
            "ports.list" => {
                let ports = ports::list_ports().await;
                json!({ "type": "ports.info", "id": id()?, "ports": ports })
            }
            "sim.list" => message("sim.devices", json!({ "id": id()? }), host.simulators.list().await),
            "sim.power" => {
                let on = field(&params, "on").and_then(Value::as_bool).unwrap_or(false);
                let done = host.simulators.power(&text(&params, "udid")?, on).await;
                message("sim.done", json!({ "id": id()? }), done)
            }
            "sim.create" => {
                let done = host.simulators.create(&text(&params, "deviceType")?, &text(&params, "name")?).await;
                message("sim.done", json!({ "id": id()? }), done)
            }
            "sim.open" => {
                if cfg!(target_os = "macos") {
                    host.simulators.open(&text(&params, "udid")?);
                }
                Value::Null
            }
            "sim.do" => {
                let udid = text(&params, "udid")?;
                let action: SimAction = serde_json::from_value(params.get("action").cloned().unwrap_or(Value::Null))
                    .map_err(|e| HostError::BadParams(format!("`action`: {e}")))?;
                if let SimAction::Record { on } = action {
                    let mut state = self.state();
                    if on {
                        state.recording.insert(udid.clone());
                    } else {
                        state.recording.remove(&udid);
                    }
                }
                let done = host.simulators.act(&udid, &loose(&params, "name"), &action).await;
                message("sim.done", json!({ "id": id()? }), done)
            }
            "sim.settings" => {
                let state = host.simulators.settings(&text(&params, "udid")?).await;
                message("sim.state", json!({ "id": id()? }), state)
            }
            "sim.input" => {
                if cfg!(target_os = "macos") {
                    let udid = text(&params, "udid")?;
                    let input: SimInput = serde_json::from_value(params.get("input").cloned().unwrap_or(Value::Null))
                        .map_err(|e| HostError::BadParams(format!("`input`: {e}")))?;
                    host.simulators.touched(&udid);
                    self.inputs.send(&udid, input);
                }
                Value::Null
            }
            "sim.watch" => {
                let udid = field(&params, "udid").and_then(Value::as_str).filter(|u| !u.is_empty());
                let stop = match udid {
                    Some(udid) if cfg!(target_os = "macos") => Some(host.simulators.watch(udid, self.push.clone())),
                    _ => None,
                };
                // Replacing the stopper drops the old one, which ends that watch.
                self.state().sim_watch = stop;
                Value::Null
            }
            "link.open" => {
                crate::tools::open_in_browser(&loose(&params, "url"));
                Value::Null
            }
            "mcp.list" => {
                let Some(cwd) = claude_cwd(&params) else { return Ok(Value::Null) };
                let answer = match seat::claude_seat(host.tools.as_ref()).await {
                    Err(problem) => json!({ "servers": [], "error": problem }),
                    Ok(seat) => match connect::list_servers(&seat, &cwd).await {
                        Ok(servers) => json!({ "servers": servers }),
                        Err(error) => json!({ "servers": [], "error": crate::cut(&error, 200) }),
                    },
                };
                message("mcp.list", json!({ "cwd": cwd }), answer)
            }
            "mcp.add" | "mcp.remove" => {
                let Some(cwd) = claude_cwd(&params) else { return Ok(Value::Null) };
                let scope = loose(&params, "scope");
                if !matches!(scope.as_str(), "user" | "project" | "local") {
                    return Ok(Value::Null);
                }
                let id = id()?;
                let error = match seat::claude_seat(host.tools.as_ref()).await {
                    Err(problem) => Some(problem),
                    Ok(seat) if method == "mcp.add" => {
                        let transport = if loose(&params, "transport") == "http" { "http" } else { "stdio" };
                        connect::add_server(&seat, &cwd, &loose(&params, "name"), &scope, transport, &loose(&params, "target")).await
                    }
                    Ok(seat) => connect::remove_server(&seat, &cwd, &loose(&params, "name"), &scope).await,
                };
                message("mcp.done", json!({ "id": id }), outcome(error))
            }
            "skills.list" => {
                let Some(cwd) = claude_cwd(&params) else { return Ok(Value::Null) };
                let seat = seat::claude_seat(host.tools.as_ref()).await.ok();
                let skills = connect::list_skills(seat.as_ref(), &cwd).await;
                json!({ "type": "skills.list", "cwd": cwd, "skills": skills })
            }
            "skills.create" => {
                let Some(cwd) = claude_cwd(&params) else { return Ok(Value::Null) };
                let seat = seat::claude_seat(host.tools.as_ref()).await.ok();
                let where_ = if loose(&params, "where") == "project" { "project" } else { "user" };
                let made =
                    connect::create_skill(seat.as_ref(), &cwd, where_, &loose(&params, "name"), &loose(&params, "description")).await;
                message("skills.created", json!({ "id": id()? }), made)
            }
            "prs.list" => {
                let folders: Vec<String> = params
                    .get("folders")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|f| crate::is_folder(f))
                    .map(str::to_owned)
                    .collect();
                let list = github::list_pull_requests(host.tools.as_ref(), git, &folders).await;
                message("prs.list", Value::Null, list)
            }
            "prs.checkout" => {
                let Some(cwd) = field(&params, "cwd").and_then(Value::as_str).filter(|c| crate::is_folder(c)) else {
                    return Ok(Value::Null);
                };
                let error =
                    github::checkout_pull_request(host.tools.as_ref(), Path::new(cwd), &loose(&params, "repo"), number(&params, "number"))
                        .await;
                message("prs.done", json!({ "id": id()? }), outcome(error))
            }
            "prs.detail" => {
                let answer = github::pull_request_detail(host.tools.as_ref(), &loose(&params, "repo"), number(&params, "number")).await;
                message("prs.detail", json!({ "id": id()? }), answer)
            }
            "prs.log" => {
                let answer = checks::check_log(&loose(&params, "url"), host.tools.as_ref()).await;
                message("prs.log", json!({ "id": id()? }), answer)
            }
            "github.status" => message("github.status", Value::Null, github::github_status(host.tools.as_ref()).await),
            "github.signin" => {
                self.sign_in();
                Value::Null
            }
            "github.cancel" => {
                if let Some(stop) = self.state().sign_in.take() {
                    stop.stop();
                }
                Value::Null
            }
            "github.switch" => {
                let error = github::switch_github(host.tools.as_ref(), &loose(&params, "login")).await;
                message("github.done", json!({ "id": id()? }), outcome(error))
            }
            "project.where" => json!({ "type": "project.where", "path": projects::projects_home().to_string_lossy() }),
            "project.create" => {
                let with_git = params.get("git") == Some(&Value::Bool(true));
                let made = projects::create_project(git, &loose(&params, "parent"), &loose(&params, "name"), with_git).await;
                message("project.made", json!({ "id": id()? }), made)
            }
            "project.clone" => {
                let name = field(&params, "name").and_then(Value::as_str);
                let made = projects::clone_project(git, &loose(&params, "parent"), &loose(&params, "url"), name).await;
                message("project.made", json!({ "id": id()? }), made)
            }
            "profile.watch" => {
                self.watch_profile();
                Value::Null
            }
            "profile.save" => {
                host.profile.save(params.get("profile").unwrap_or(&Value::Null));
                Value::Null
            }
            "background.watch" => {
                self.watch_background();
                Value::Null
            }
            "background.save" => {
                // Absent is not null: only null removes the picture.
                if let Some(picture) = params.get("picture") {
                    host.background.save(picture);
                }
                Value::Null
            }
            other => return Err(HostError::Unknown(other.to_owned())),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testkit::no_git;
    use crate::tools::fake::FakeTools;

    fn host() -> (Arc<Host>, tempfile::TempDir) {
        let data = tempfile::tempdir().unwrap();
        let mut config = HostConfig { data_dir: Some(data.path().to_owned()), ..HostConfig::default() };
        config.terminal.shell = PathBuf::from("/bin/sh");
        config.terminal.args = Vec::new();
        (Host::with(config, no_git(), Arc::new(FakeTools::missing())), data)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn says_ready_then_answers_in_the_window_shapes() {
        let (host, dir) = host();
        let (session, mut rx) = host.serve();
        let ready = rx.recv().await.unwrap();
        assert_eq!(ready["type"], "ready");
        assert_eq!(ready["platform"], crate::platform());
        assert_eq!(ready["shell"], "/bin/sh");

        let folder = dir.path().to_string_lossy().into_owned();
        let changes = session.handle("git.status", json!({ "type": "git.status", "id": "1", "path": folder })).await.unwrap();
        assert_eq!(
            changes,
            json!({ "type": "git.changes", "id": "1", "repo": false, "root": folder, "branch": null, "files": [], "git": "missing" })
        );
        let done = session.handle("fs.create", json!({ "id": "2", "path": format!("{folder}/a.txt"), "dir": false })).await.unwrap();
        assert_eq!(done, json!({ "type": "fs.done", "id": "2", "ok": true }));
        let listed = session.handle("fs.list", json!({ "id": "3", "path": folder })).await.unwrap();
        assert_eq!(listed["type"], "fs.entries");
        assert!(listed["entries"].as_array().unwrap().iter().any(|e| e["name"] == "a.txt" && e["ignored"] == false));
        let pr = session.handle("prs.detail", json!({ "id": "4", "repo": "o/r", "number": 1 })).await.unwrap();
        assert_eq!(pr, json!({ "type": "prs.detail", "id": "4", "error": "The GitHub CLI isn’t installed." }));
        let mcp = session.handle("mcp.list", json!({ "cwd": "" })).await.unwrap();
        assert_eq!(mcp, json!({ "type": "mcp.list", "cwd": "", "servers": [], "error": seat::NO_CLAUDE }));
        // A folder that isn't there: no answer, as before.
        assert_eq!(session.handle("mcp.list", json!({ "cwd": "/not/here" })).await.unwrap(), Value::Null);
        assert!(matches!(session.handle("nope", json!({})).await, Err(HostError::Unknown(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pushes_watched_profile_changes_to_every_window() {
        let (host, _dir) = host();
        let (first, mut first_rx) = host.serve();
        let (second, mut second_rx) = host.serve();
        first_rx.recv().await.unwrap();
        second_rx.recv().await.unwrap();
        first.deliver(json!({ "type": "profile.watch" })).await;
        second.deliver(json!({ "type": "profile.watch" })).await;
        assert_eq!(first_rx.recv().await.unwrap(), json!({ "type": "profile.state", "profile": { "name": "" } }));
        assert_eq!(second_rx.recv().await.unwrap()["profile"]["name"], "");
        first.deliver(json!({ "type": "profile.save", "profile": { "name": " Ada " } })).await;
        assert_eq!(first_rx.recv().await.unwrap()["profile"]["name"], "Ada");
        assert_eq!(second_rx.recv().await.unwrap()["profile"]["name"], "Ada");
        second.close().await;
        first.deliver(json!({ "type": "background.watch" })).await;
        assert_eq!(first_rx.recv().await.unwrap(), json!({ "type": "background.state" }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_a_terminal_through_messages_and_ends_it_with_the_window() {
        let (host, _dir) = host();
        let (session, mut rx) = host.serve();
        rx.recv().await.unwrap();
        session.deliver(json!({ "type": "pty.open", "id": "p", "cols": 80, "rows": 24 })).await;
        session.deliver(json!({ "type": "pty.input", "id": "p", "data": "echo O''K\n" })).await;
        let mut seen = String::new();
        while !seen.contains("OK") {
            let message = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap();
            if message["type"] == "pty.data" {
                seen.push_str(message["data"].as_str().unwrap());
            }
        }
        session.close().await;
        assert!(session.terminals().ids().is_empty() || !session.push().is_open());
        host.shutdown().await;
    }
}
