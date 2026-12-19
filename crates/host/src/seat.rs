//! What starts Claude Code for Settings' Connections and Skills. The server owns agents and
//! their accounts, so the host does not keep any: it uses the `claude` found on this computer
//! with its own default configuration (~/.claude), and writes nothing of its own anywhere.

use std::path::PathBuf;

use crate::tools::{Tool, Toolbox};

/// A Claude Code to ask: the tool, its configuration folder (None: its default) and the key
/// that keeps two starts on one sign-in apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub tool: Tool,
    pub dir: Option<PathBuf>,
    pub key: String,
}

pub const NO_CLAUDE: &str = "Claude Code isn’t installed on this computer.";

/// The installed claude with its own default configuration, or why there is none.
pub async fn claude_seat(tools: &dyn Toolbox) -> Result<Seat, String> {
    match tools.locate("claude").await {
        Some(tool) => Ok(Seat { tool, dir: None, key: "claude".to_owned() }),
        None => Err(NO_CLAUDE.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fake::FakeTools;

    #[tokio::test]
    async fn starts_the_installed_claude_with_its_own_default_configuration() {
        let tools = FakeTools::new(|_, _| Default::default());
        let seat = claude_seat(&tools).await.unwrap();
        assert_eq!(*tools.located.lock().unwrap(), vec!["claude".to_owned()]);
        assert_eq!(seat, Seat { tool: Tool::at("gh"), dir: None, key: "claude".into() });
    }

    #[tokio::test]
    async fn says_why_when_claude_is_missing() {
        assert_eq!(claude_seat(&FakeTools::missing()).await, Err(NO_CLAUDE.to_owned()));
    }
}
