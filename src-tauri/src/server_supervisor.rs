//! Bridge: runs the original Node server (`apps/server`) as a sidecar until the Rust server
//! replaces it. Port of the useful part of `apps/desktop/src/server-supervisor.ts`.
//!
//! An installed build ships its own Node and the server next to the executable (`resources/`,
//! staged by `tools/scripts/stage-sidecar.mjs`); that pair is used first. Otherwise (a dev build):
//! Node is `EGOISTA_NODE`, else `node` on PATH (the server needs Node >= 22.18), and the entry is
//! `EGOISTA_SERVER_MAIN`, else `<repo>/apps/server/dist/main.js`.
//! Data lives in the app's own data folder, never in the original app's folder.
use egoista_proc::{ChildControl, OwnedSpawnOptions, spawn_owned};
use std::{path::PathBuf, process::Stdio};
use tauri::{AppHandle, Manager};
use tokio::{io::{AsyncBufReadExt, BufReader}, process::Command, sync::Mutex};

pub const PORT: u16 = 4311;

#[derive(Default)]
pub struct ServerSupervisor {
    child: Mutex<Option<ChildControl>>,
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

impl ServerSupervisor {
    /// Starts the server unless something already answers on the port (a dev server, say).
    pub async fn start(&self, app: &AppHandle) {
        if tokio::net::TcpStream::connect(("127.0.0.1", PORT)).await.is_ok() {
            tracing::info!("server already listening on {PORT}; not starting one");
            return;
        }
        let (node, main) = match bundled(app) {
            Some(pair) => pair,
            None => {
                let main = entry();
                if !main.exists() {
                    tracing::error!("server entry missing: {} (run `pnpm --filter @harness/server... build`)", main.display());
                    return;
                }
                let Some(node) = find_node() else {
                    tracing::error!("no Node >= 22.18 found (set EGOISTA_NODE to its path)");
                    return;
                };
                (node, main)
            }
        };
        let data = app.path().app_data_dir().unwrap_or_else(|_| std::env::temp_dir().join("egoista"));
        tracing::info!("server: using {}", node.display());
        let mut cmd = Command::new(node);
        cmd.arg(&main)
            .env("HARNESS_DATA_DIR", &data)
            .env("HARNESS_PORT", PORT.to_string())
            .env("HARNESS_EDITION", "egoista")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = match spawn_owned(cmd, OwnedSpawnOptions::default()) {
            Ok(c) => c,
            Err(error) => return tracing::error!("cannot start the server: {error}"),
        };
        let (control, _stdin, stdout, stderr) = child.into_parts();
        if let Some(out) = stdout {
            log_lines("out", out);
        }
        if let Some(err) = stderr {
            log_lines("err", err);
        }
        *self.child.lock().await = Some(control);
    }

    /// App quitting: stop the server's whole process tree.
    pub async fn stop(&self) {
        if let Some(child) = self.child.lock().await.take() {
            let _ = child.kill_tree().await;
        }
    }
}

fn log_lines(name: &'static str, stream: impl tokio::io::AsyncRead + Send + Unpin + 'static) {
    tauri::async_runtime::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::info!(target: "server", "{name}: {line}");
        }
    });
}
