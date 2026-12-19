//! Bridge: runs the original Node server (`apps/server`) as a sidecar until the Rust server
//! replaces it. Port of the useful part of `apps/desktop/src/server-supervisor.ts`.
//!
//! Node resolution: `EGOISTA_NODE`, else `node` on PATH (the server needs Node >= 22.18).
//! Entry: `EGOISTA_SERVER_MAIN`, else `<repo>/apps/server/dist/main.js`.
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

fn entry() -> PathBuf {
    std::env::var_os("EGOISTA_SERVER_MAIN").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../apps/server/dist/main.js")
    })
}

impl ServerSupervisor {
    /// Starts the server unless something already answers on the port (a dev server, say).
    pub async fn start(&self, app: &AppHandle) {
        if tokio::net::TcpStream::connect(("127.0.0.1", PORT)).await.is_ok() {
            tracing::info!("server already listening on {PORT}; not starting one");
            return;
        }
        let main = entry();
        if !main.exists() {
            tracing::error!("server entry missing: {} (run `pnpm --filter @harness/server... build`)", main.display());
            return;
        }
        let data = app.path().app_data_dir().unwrap_or_else(|_| std::env::temp_dir().join("egoista"));
        let node = std::env::var_os("EGOISTA_NODE").unwrap_or_else(|| "node".into());
        let mut cmd = Command::new(node);
        cmd.arg(&main)
            .env("HARNESS_DATA_DIR", &data)
            .env("HARNESS_PORT", PORT.to_string())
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
