//! Page <-> host transport. The page's MessagePort (see bridge.js) is forwarded here as JSON and
//! served by `egoista-host`, the port of the designer's host process. One session per window
//! load: a reload calls `host_connect` again, which closes the previous session's terminals.
use egoista_host::{Host, HostConfig, Session};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tauri::{State, ipc::Channel};

pub struct HostLink {
    host: Arc<Host>,
    session: Mutex<Option<Arc<Session>>>,
}

impl Default for HostLink {
    fn default() -> Self {
        Self { host: Host::new(HostConfig::default()), session: Mutex::new(None) }
    }
}

impl HostLink {
    /// App quitting: end every window's terminals as process trees.
    pub async fn shutdown(&self) {
        self.host.shutdown().await;
    }
}

#[tauri::command]
pub async fn host_connect(link: State<'_, HostLink>, on_message: Channel<Value>) -> Result<(), String> {
    let (session, mut rx) = link.host.serve();
    let previous = link.session.lock().unwrap().replace(session);
    if let Some(old) = previous {
        old.close().await;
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

#[tauri::command]
pub async fn host_post(link: State<'_, HostLink>, message: Value) -> Result<(), String> {
    let session = link.session.lock().unwrap().clone();
    if let Some(session) = session {
        // Not awaited inline: a slow git call must not hold up the next message.
        tauri::async_runtime::spawn(async move { session.deliver(message).await });
    }
    Ok(())
}
