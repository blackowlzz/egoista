//! Page <-> host transport. The page's MessagePort (see bridge.js) is forwarded here as JSON.
//! `egoista-host` (crates/host) will own the dispatcher; until it is wired, messages are
//! accepted and dropped so the interface loads.
use serde_json::Value;
use std::sync::Mutex;
use tauri::{State, ipc::Channel};

#[derive(Default)]
pub struct HostLink {
    out: Mutex<Option<Channel<Value>>>,
}

#[allow(dead_code)] // used once crates/host is wired in
impl HostLink {
    /// Push a host message to the page.
    pub fn push(&self, message: Value) {
        if let Some(ch) = self.out.lock().unwrap().as_ref() {
            let _ = ch.send(message);
        }
    }
}

#[tauri::command]
pub fn host_connect(link: State<'_, HostLink>, on_message: Channel<Value>) {
    *link.out.lock().unwrap() = Some(on_message);
}

#[tauri::command]
pub fn host_post(_link: State<'_, HostLink>, message: Value) {
    tracing::debug!(?message, "host message (dispatcher not wired yet)");
}
