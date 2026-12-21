//! The desktop host: terminals, project files, git, GitHub (through `gh`), MCP servers and
//! skills (through `claude`), the profile and background picture, and the iOS Simulator,
//! for the interface. Port of `apps/desktop/src/host/*` plus the desktop's path guards.
//!
//! Messages are `serde_json::Value` until `egoista-host-contracts` lands: a window's requests
//! go through [`HostHandler::handle`] (`method` is the message's `type`, `params` the whole
//! message) and what the host says on its own (terminal output, sign-in steps, watched state)
//! arrives on the session's push channel.

pub mod background;
pub mod checks;
mod collate;
pub mod connect;
pub mod git;
pub mod github;
mod host;
pub mod panel;
pub mod paths;
pub mod ports;
pub mod profile;
pub mod projects;
pub mod seat;
pub mod sim_input;
pub mod simulator;
mod spawn;
pub mod terminal;
pub mod tools;
mod utf8;

#[cfg(test)]
mod testkit;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::Value;

pub use host::{Host, HostConfig, Session};

/// The product name terminals announce as `TERM_PROGRAM` (`@harness/contracts/product`).
pub const PRODUCT_NAME: &str = "Egoista";

/// How a request failed.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("unknown message type: {0}")]
    Unknown(String),
    #[error("bad message: {0}")]
    BadParams(String),
    #[error("terminal: {0}")]
    Terminal(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = HostError> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_bytes_the_way_the_bridge_reads_them() {
        let value = bytes_value(&[0, 1, 255]);
        assert_eq!(value, serde_json::json!({ "$u8": "AAH/" }));
        assert_eq!(bytes_of(&value), Some(vec![0, 1, 255]));
        assert_eq!(bytes_of(&serde_json::json!("AAH/")), None);
        assert_eq!(bytes_of(&serde_json::json!({ "$u8": "AAH/", "x": 1 })), None);
    }
}

/// Answers one window message. `method` is the message's `type`; `params` the message. The
/// answer is the host message to send back (`Value::Null`: none); anything said later goes to
/// the session's push channel.
#[async_trait]
pub trait HostHandler: Send + Sync {
    async fn handle(&self, method: &str, params: Value) -> Result<Value>;
}

/// Where a session's own messages go: a bounded channel, so a window that reads slowly holds
/// back terminal output instead of letting it pile up. Closed with the session.
#[derive(Clone, Debug)]
pub struct Push {
    tx: tokio::sync::mpsc::Sender<Value>,
    open: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Push {
    /// A push channel holding at most `bound` messages the window hasn't taken yet.
    pub fn channel(bound: usize) -> (Push, tokio::sync::mpsc::Receiver<Value>) {
        let (tx, rx) = tokio::sync::mpsc::channel(bound.max(1));
        (Push { tx, open: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)) }, rx)
    }

    /// Sends a message, waiting while the channel is full; dropped once the session closed.
    pub async fn send(&self, message: Value) {
        if self.is_open() {
            let _ = self.tx.send(message).await;
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.load(std::sync::atomic::Ordering::Acquire) && !self.tx.is_closed()
    }

    pub(crate) fn close(&self) {
        self.open.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// The node `process.platform` name of this computer, as `ready` reports it.
pub fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "freebsd") {
        "freebsd"
    } else {
        std::env::consts::OS
    }
}

/// The user's home folder.
pub fn home_dir() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// Bytes on the wire (`Uint8Array` in the TS host): tagged `{"$u8": "<base64>"}`, as
/// `src-tauri/src/bridge.js` turns them back into a `Uint8Array`.
pub fn bytes_value(bytes: &[u8]) -> Value {
    use base64::Engine;
    serde_json::json!({ "$u8": base64::engine::general_purpose::STANDARD.encode(bytes) })
}

/// The bytes of a `{"$u8": "<base64>"}` value from the window; None for anything else.
pub fn bytes_of(value: &Value) -> Option<Vec<u8>> {
    use base64::Engine;
    let text = value.as_object().filter(|o| o.len() == 1)?.get("$u8")?.as_str()?;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

/// Whether `path` is a folder that exists.
pub(crate) fn is_folder(path: impl AsRef<Path>) -> bool {
    std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

/// Milliseconds since the epoch of a file's modification, as node's `mtimeMs`.
pub(crate) fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Truncates to at most `max` chars (JS `slice(0, max)` counts UTF-16 units; chars are close
/// enough for display text and never split a character).
pub(crate) fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => text[..at].to_owned(),
        None => text.to_owned(),
    }
}
