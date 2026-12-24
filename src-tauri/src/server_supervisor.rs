//! Bridge: runs the original Node server (`apps/server`) as a sidecar until the Rust server
//! replaces it. Port of the useful part of `apps/desktop/src/server-supervisor.ts`: a server that
//! dies comes back with backoff, one that cannot start says why in the interface, and the page
//! only talks to the server this app started (a token it presents when it connects).
//!
//! An installed build ships its own Node and the server next to the executable (`resources/`,
//! staged by `tools/scripts/stage-sidecar.mjs`); that pair is used first. Otherwise (a dev build):
//! Node is `EGOISTA_NODE`, else `node` on PATH (the server needs Node >= 22.18), and the entry is
//! `EGOISTA_SERVER_MAIN`, else `<repo>/apps/server/dist/main.js`.
//! Data lives in the app's own data folder, never in the original app's folder.
use egoista_proc::{ChildControl, OwnedSpawnOptions, spawn_owned};
use serde::Serialize;
use std::{
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{ChildStdin, Command},
    sync::{Notify, watch},
};

pub const PORT: u16 = 4311;
/// What the server prints once it accepts connections (`apps/server/src/server.ts`).
const READY_LINE: &str = "[server] listening on ";
/// A run that lasted this long was healthy: the next failure starts the backoff over.
const HEALTHY_RUN: Duration = Duration::from_secs(30);
/// After this many failures in a row only Retry starts the server again.
const MAX_FAILURES: u32 = 8;
/// How long the server gets to save and close by itself when the app quits.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(3);
const MAX_REASON: usize = 300;

/// Why the server did not start; `ServerStartFailure` in `apps/ui/src/engine/lib/server-bridge.ts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Failure {
    PortTaken { port: u16 },
    Failed { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Status {
    Starting,
    Ready,
    Failed(Failure),
}

struct Running {
    control: ChildControl,
    /// Kept open while the app lives: the server stops when it closes, however the app ended.
    stdin: Option<ChildStdin>,
}

pub struct ServerSupervisor {
    /// The page presents it, so it never talks to another program's server. None: a developer's
    /// own server is in use.
    token: Option<String>,
    status: watch::Sender<Status>,
    retry: Notify,
    stopping: watch::Sender<bool>,
    running: Mutex<Option<Running>>,
}

impl ServerSupervisor {
    /// A debug build uses a server that already runs on the port (a dev server, say).
    pub fn new() -> Self {
        let external = cfg!(debug_assertions)
            && std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], PORT).into(), Duration::from_millis(200)).is_ok();
        ServerSupervisor {
            token: (!external).then(|| uuid::Uuid::new_v4().simple().to_string()),
            status: watch::Sender::new(if external { Status::Ready } else { Status::Starting }),
            retry: Notify::new(),
            stopping: watch::Sender::new(false),
            running: Mutex::new(None),
        }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    fn running(&self) -> MutexGuard<'_, Option<Running>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, app: &AppHandle, status: Status) {
        let failure = match &status {
            Status::Failed(failure) => Some(failure.clone()),
            _ => None,
        };
        self.status.send_replace(status);
        let _ = app.emit("shell://server-failure", failure);
    }

    /// Keeps the server running until [`ServerSupervisor::stop`].
    pub async fn run(&self, app: &AppHandle) {
        let Some(token) = self.token.clone() else {
            tracing::info!("server already listening on {PORT}; not starting one");
            return;
        };
        let mut stopping = self.stopping.subscribe();
        let mut failures = 0;
        while !*stopping.borrow_and_update() {
            let started = Instant::now();
            let (was_ready, failure) = match self.launch(app, &token).await {
                Ok(ended) => ended,
                Err(reason) => (false, Failure::Failed { reason }),
            };
            if *stopping.borrow_and_update() {
                return;
            }
            tracing::warn!("the server stopped: {failure:?}");
            if was_ready && started.elapsed() >= HEALTHY_RUN {
                failures = 0;
            }
            failures += 1;
            let give_up = failures >= MAX_FAILURES || matches!(failure, Failure::PortTaken { .. });
            // A server that ran and died comes back on its own; the page is already reconnecting.
            if !was_ready || give_up {
                self.set(app, Status::Failed(failure));
            } else {
                self.status.send_replace(Status::Starting);
            }
            let pause = async {
                if give_up { std::future::pending::<()>().await } else { tokio::time::sleep(restart_delay(failures)).await }
            };
            tokio::select! {
                _ = pause => {}
                _ = self.retry.notified() => {
                    failures = 0;
                    self.set(app, Status::Starting);
                }
                _ = stopping.changed() => return,
            }
        }
    }

    /// One run of the server, until it exits: whether it ever listened, and why it ended.
    async fn launch(&self, app: &AppHandle, token: &str) -> Result<(bool, Failure), String> {
        let (node, main) = match bundled(app) {
            Some(pair) => pair,
            None => {
                let main = entry();
                if !main.exists() {
                    return Err(format!("{} is missing (build the server first)", main.display()));
                }
                let node = tokio::task::spawn_blocking(find_node).await.ok().flatten();
                (node.ok_or("no Node 22.18 or newer was found (set EGOISTA_NODE to its path)")?, main)
            }
        };
        let data = app.path().app_data_dir().map_err(|e| format!("no data folder: {e}"))?;
        tracing::info!("server: using {}", node.display());
        let mut cmd = Command::new(node);
        cmd.arg(&main)
            .env("HARNESS_DATA_DIR", &data)
            .env("HARNESS_PORT", PORT.to_string())
            .env("HARNESS_EDITION", "egoista")
            .env("HARNESS_INSTANCE_TOKEN", token)
            .env("HARNESS_STOP_WITH_STDIN", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = spawn_owned(cmd, OwnedSpawnOptions::default()).map_err(|e| e.to_string())?;
        let (control, stdin, stdout, stderr) = child.into_parts();
        *self.running() = Some(Running { control: control.clone(), stdin });
        // The app began quitting while this was being started: `stop` saw nothing to stop.
        if *self.stopping.borrow() {
            self.end_running().await;
        }

        let said = Arc::new(Mutex::new(Said::default()));
        let out = stdout.map(|out| read_lines("out", out, said.clone(), self.status.clone(), app.clone()));
        let err = stderr.map(|err| read_lines("err", err, said.clone(), self.status.clone(), app.clone()));
        let exit = control.wait().await;
        // Its last words may still be in the pipes; a process it left behind can hold them open.
        for reader in [out, err].into_iter().flatten() {
            let _ = tokio::time::timeout(Duration::from_millis(500), reader).await;
        }
        self.running().take();
        let said = said.lock().unwrap_or_else(|e| e.into_inner());
        let failure = match (said.taken_port, &said.last_error) {
            (Some(port), _) => Failure::PortTaken { port },
            (None, Some(reason)) => Failure::Failed { reason: reason.clone() },
            (None, None) => Failure::Failed { reason: format!("it stopped ({exit:?})") },
        };
        Ok((said.ready, failure))
    }

    /// App quitting: the server saves and closes by itself, else its whole process tree is killed.
    pub async fn stop(&self) {
        self.stopping.send_replace(true);
        self.end_running().await;
    }

    async fn end_running(&self) {
        let Some(Running { control, stdin }) = self.running().take() else { return };
        drop(stdin);
        if tokio::time::timeout(SHUTDOWN_LIMIT, control.wait()).await.is_err() {
            tracing::warn!("the server did not stop in time; killing it");
        }
        // Also after a clean exit: whatever it left in its process group ends with it.
        let _ = control.kill_tree().await;
    }
}

/// What the server wrote during one run.
#[derive(Default)]
struct Said {
    ready: bool,
    taken_port: Option<u16>,
    last_error: Option<String>,
}

/// 0.5 s, 1 s, 2 s, 4 s, 8 s, then 15 s.
fn restart_delay(failures: u32) -> Duration {
    Duration::from_millis((500 << failures.saturating_sub(1).min(5)).min(15_000))
}

/// The port of the server's own "port N is already in use" line.
fn taken_port(line: &str) -> Option<u16> {
    let (port, rest) = line.trim().strip_prefix("[server] port ")?.split_once(' ')?;
    rest.starts_with("is already in use").then(|| port.parse().ok())?
}

/// Whether a stderr line can say why the server stopped: not a stack frame, a caret, the source
/// line Node quotes, or its version.
fn is_reason(line: &str) -> bool {
    let text = line.trim();
    !(text.is_empty()
        || text.starts_with("at ")
        || text.starts_with("file:///")
        || text.starts_with("Node.js v")
        || text.starts_with("throw")
        || text.chars().all(|c| "^{} ".contains(c))
        || line.starts_with(char::is_whitespace))
}

fn read_lines(
    name: &'static str,
    stream: impl AsyncRead + Send + Unpin + 'static,
    said: Arc<Mutex<Said>>,
    status: watch::Sender<Status>,
    app: AppHandle,
) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        let mut reader = BufReader::new(stream);
        let mut bytes = Vec::new();
        // Read as bytes: one line that isn't UTF-8 must not end the reading and fill the pipe.
        while matches!(reader.read_until(b'\n', &mut bytes).await, Ok(n) if n > 0) {
            let line = String::from_utf8_lossy(&bytes).trim_end().to_owned();
            bytes.clear();
            tracing::info!(target: "server", "{name}: {line}");
            let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
            if said.ready {
                continue;
            }
            if line.starts_with(READY_LINE) {
                said.ready = true;
                status.send_replace(Status::Ready);
                let _ = app.emit("shell://server-failure", None::<Failure>);
            } else if name == "err" {
                said.taken_port = said.taken_port.or_else(|| taken_port(&line));
                if is_reason(&line) {
                    said.last_error = Some(line.trim_start_matches("[server] ").chars().take(MAX_REASON).collect());
                }
            }
        }
    })
}

/// Settles once the server listens, or a start failed.
#[tauri::command]
pub async fn server_listening(server: State<'_, ServerSupervisor>) -> Result<(), ()> {
    let _ = server.status.subscribe().wait_for(|status| *status != Status::Starting).await;
    Ok(())
}

#[tauri::command]
pub fn server_failure(server: State<'_, ServerSupervisor>) -> Option<Failure> {
    match &*server.status.borrow() {
        Status::Failed(failure) => Some(failure.clone()),
        _ => None,
    }
}

/// Starts the server again after a failure; false when none is to be started.
#[tauri::command]
pub fn server_retry(server: State<'_, ServerSupervisor>) -> bool {
    let failed = matches!(&*server.status.borrow(), Status::Failed(_));
    if failed {
        server.retry.notify_one();
    }
    failed
}

/// A path the way Node wants it: Tauri can hand out Windows paths with the `\\?\` prefix, which
/// Node's module loader does not always take.
fn plain(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

/// The Node and server main that ship inside an installed build, when both are there.
fn bundled(app: &AppHandle) -> Option<(PathBuf, PathBuf)> {
    let root = plain(app.path().resource_dir().ok()?).join("resources");
    let node = root.join(if cfg!(windows) { "node.exe" } else { "node" });
    let main = root.join("server").join("dist").join("main.js");
    (node.exists() && main.exists()).then_some((node, main))
}

fn entry() -> PathBuf {
    std::env::var_os("EGOISTA_SERVER_MAIN").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../apps/server/dist/main.js")
    })
}

/// `node --version` -> (major, minor).
fn node_version(node: &std::path::Path) -> Option<(u32, u32)> {
    let out = std::process::Command::new(node).arg("--version").output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let mut parts = text.trim().trim_start_matches('v').split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// First Node that is new enough (`node:sqlite` needs >= 22.18): `EGOISTA_NODE`, then every
/// `node` on PATH, then the usual install spots. A GUI launch often has a PATH that lists an
/// old user-local Node before the system one, so the first hit is not enough.
fn find_node() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(explicit) = std::env::var_os("EGOISTA_NODE") {
        candidates.push(explicit.into());
    }
    if let Some(path) = std::env::var_os("PATH") {
        let name = if cfg!(windows) { "node.exe" } else { "node" };
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join(name)));
    }
    candidates.extend(["/usr/bin/node", "/usr/local/bin/node", "/opt/homebrew/bin/node"].map(PathBuf::from));
    candidates.into_iter().find(|c| node_version(c).is_some_and(|v| v >= (22, 18)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_up_to_a_cap() {
        let delays: Vec<_> = [1, 2, 3, 5, 6, 40].map(|n| restart_delay(n).as_millis()).into();
        assert_eq!(delays, [500, 1_000, 2_000, 8_000, 15_000, 15_000]);
    }

    #[test]
    fn reads_the_taken_port() {
        assert_eq!(taken_port("[server] port 4311 is already in use — another server"), Some(4311));
        assert_eq!(taken_port("[server] port x is already in use"), None);
        assert_eq!(taken_port("[server] listening on ws://127.0.0.1:4311"), None);
    }

    #[test]
    fn keeps_only_lines_that_say_why() {
        assert!(is_reason("Error: Cannot find module 'ws'"));
        for noise in ["", "    at main (file:///x.js:1:2)", "      ^", "Node.js v26.1.0", "file:///x.js:3", "}"] {
            assert!(!is_reason(noise), "{noise}");
        }
    }

    #[test]
    fn failures_match_the_interface() {
        let json = |f: Failure| serde_json::to_value(f).unwrap();
        assert_eq!(json(Failure::PortTaken { port: 1 }), serde_json::json!({ "kind": "port-taken", "port": 1 }));
        assert_eq!(
            json(Failure::Failed { reason: "x".into() }),
            serde_json::json!({ "kind": "failed", "reason": "x" })
        );
    }
}
