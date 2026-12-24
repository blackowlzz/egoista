//! Page <-> host transport. The page's MessagePort (see bridge.js) is forwarded here as JSON and
//! served by `egoista-host`, the port of the designer's host process. One session per window and
//! load: a reload calls `host_connect` again, which closes that window's previous terminals.
use egoista_host::{Host, HostConfig, Session};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use tauri::{State, WebviewWindow, ipc::Channel};
use tokio::sync::mpsc;

/// A window's session, and what it types into each terminal, in order.
#[derive(Clone)]
struct Link {
    session: Arc<Session>,
    typing: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>>,
}

pub struct HostLink {
    host: Arc<Host>,
    /// By window label.
    links: Mutex<HashMap<String, Link>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl HostLink {
    /// `data`: where the profile and the background picture are kept.
    pub fn new(data: Option<PathBuf>) -> Self {
        let mut config = HostConfig::default();
        config.data_dir = config.data_dir.or(data);
        Self { host: Host::new(config), links: Mutex::default() }
    }

    /// App quitting: end every window's terminals as process trees.
    pub async fn shutdown(&self) {
        self.host.shutdown().await;
    }

    /// A window is gone: its terminals go too.
    pub fn window_closed(&self, label: &str) {
        if let Some(link) = lock(&self.links).remove(label) {
            tauri::async_runtime::spawn(async move { link.session.close().await });
        }
    }
}

impl Link {
    /// Serves one message. Called in the order the page sent them.
    async fn post(&self, message: Value) {
        let kind = message.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            // What is typed keeps its order. A terminal that reads slowly holds back only itself.
            "pty.input" => {
                let id = message.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
                let mut typing = lock(&self.typing);
                let queue = typing.entry(id).or_insert_with(|| {
                    let (tx, mut rx) = mpsc::unbounded_channel();
                    let session = self.session.clone();
                    tauri::async_runtime::spawn(async move {
                        while let Some(message) = rx.recv().await {
                            session.deliver(message).await;
                        }
                    });
                    tx
                });
                let _ = queue.send(message);
            }
            // Quick, and their order matters: a terminal closed before it opened would stay, and
            // of two saves the last one counts.
            "pty.open" | "pty.resize" | "pty.close" | "sim.input" | "sim.watch" | "profile.save"
            | "background.save" => {
                if kind == "pty.close" {
                    let id = message.get("id").and_then(Value::as_str).unwrap_or_default();
                    lock(&self.typing).remove(id);
                }
                self.session.deliver(message).await;
            }
            // Not awaited: a slow git call must not hold up the next message.
            _ => {
                let session = self.session.clone();
                tauri::async_runtime::spawn(async move { session.deliver(message).await });
            }
        }
    }
}

#[tauri::command]
pub async fn host_connect(
    window: WebviewWindow,
    link: State<'_, HostLink>,
    on_message: Channel<Value>,
) -> Result<(), String> {
    let (session, mut rx) = link.host.serve();
    let next = Link { session, typing: Arc::default() };
    let previous = lock(&link.links).insert(window.label().to_owned(), next);
    if let Some(old) = previous {
        old.session.close().await;
    }
    tauri::async_runtime::spawn(async move {
        while let Some(message) = rx.recv().await {
            if on_message.send(message).is_err() {
                break;
            }
        }
    });
    Ok(())
}

/// The page sends one batch at a time (bridge.js), so batches arrive in order too.
#[tauri::command]
pub async fn host_post(window: WebviewWindow, link: State<'_, HostLink>, messages: Vec<Value>) -> Result<(), String> {
    let found = lock(&link.links).get(window.label()).cloned();
    if let Some(found) = found {
        for message in messages {
            found.post(message).await;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread")]
    async fn typing_reaches_a_terminal_in_order() {
        let folder = std::env::temp_dir().join(format!("egoista-typing-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // Not the machine's own shell, whose settings may take seconds or read keys themselves.
        let mut config = HostConfig::default();
        config.terminal.shell = "/bin/sh".into();
        config.terminal.args = Vec::new();
        let host = HostLink { host: Host::new(config), links: Mutex::default() };
        let (session, mut rx) = host.host.serve();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let link = Link { session, typing: Arc::default() };
        link.post(json!({ "type": "pty.open", "id": "t", "cols": 80, "rows": 24, "cwd": folder })).await;
        let text: String = (0..300).map(|n| format!("{n},")).collect();
        for c in format!("printf '%s' '{text}' > typed.tmp; mv typed.tmp typed\n").chars() {
            link.post(json!({ "type": "pty.input", "id": "t", "data": c.to_string() })).await;
        }
        let file = folder.join("typed");
        for _ in 0..200 {
            if file.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let typed = std::fs::read_to_string(&file).unwrap_or_default();
        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(typed, text);
    }
}
