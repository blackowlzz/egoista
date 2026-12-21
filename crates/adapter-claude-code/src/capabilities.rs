//! What the Claude Code engine offers (port of `capabilities.ts`).
use std::sync::LazyLock;

use egoista_contracts as c;
use serde_json::{Value, json};

/// The product name the user-facing strings use (`PRODUCT_NAME` in contracts).
pub const PRODUCT_NAME: &str = "Egoista";

/// Claude reports the servers its own settings, plugins and claude.ai load. The product adds
/// project servers to new sessions. An inherited server is not hidden per project, because that
/// would change Claude's own configuration.
pub static CLAUDE_MCP_CAPABILITIES: LazyLock<c::McpCapabilities> = LazyLock::new(|| {
    serde_json::from_value(json!({
        "inventory": true, "add": true, "update": true, "remove": true, "reload": false,
        "startOAuth": true, "cancelOAuth": false, "hideInherited": false, "signOut": true,
        "reconnect": true, "removeInherited": true,
    }))
    .expect("mcp capabilities")
});

/// The runtime ids a session can run through. The Rust port has no Agent SDK: every session
/// drives `claude -p` itself, which is the TS `cli` runtime.
pub const CLAUDE_RUNTIME_IDS: &[&str] = &["cli"];

pub fn is_claude_runtime(value: Option<&str>) -> bool {
    value.is_some_and(|v| CLAUDE_RUNTIME_IDS.contains(&v))
}

pub static CLAUDE_CAPABILITIES: LazyLock<c::Capabilities> = LazyLock::new(|| {
    serde_json::from_value(json!({
        "steer": true,
        "fork": false,
        "interrupt": true,
        "reasoningItems": true,
        "approvals": true,
        "userInput": true,
        "autoReview": true,
        "images": true,
        // task_progress messages count each agent's tool calls and tokens while it runs.
        "subagents": "progress",
        "subagentTranscript": true,
        // Every process can run in another CLAUDE_CONFIG_DIR (account_home.rs).
        "multipleAccounts": true,
        "runtimes": [{
            "id": "cli",
            "label": "claude -p",
            "description": format!("{PRODUCT_NAME} runs claude -p itself"),
        }],
        // Its own plan permission mode: it may write only its plan file, and hands the plan over
        // through ExitPlanMode.
        "plan": "native",
        // Claude Code compacts about 13K tokens short of a 200K window by default, and ignores
        // an override later than that. 1M applies only where the model offers it.
        "context": {
            "windows": [200_000, 1_000_000],
            "compaction": true,
            "compactionOff": true,
            "defaultCompactAt": 93,
            "latestCompactAt": 93,
        },
    }))
    .expect("capabilities")
});

/// Keeps unsupported provider operations out of saved project configuration too. `server` is
/// the serialized `McpServerConfig`.
pub fn validate_claude_mcp_server(server: &Value) -> Result<(), String> {
    if server.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Err("Claude Code cannot hide an inherited MCP server without changing its own configuration. Remove this project override and manage that server in Claude Code.".into());
    }
    let id = server.get("id").and_then(Value::as_str).unwrap_or_default();
    // Names are copied into ordinary objects; this one cannot survive that copy.
    if id == "__proto__" {
        return Err("Claude Code cannot use the MCP server id \"__proto__\". Choose another id.".into());
    }
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        return Err("Claude Code MCP server ids can contain only letters, numbers, hyphens, and underscores.".into());
    }
    let transport = server.get("transport");
    if transport.and_then(|t| t.get("type")).and_then(Value::as_str) == Some("stdio")
        && transport.and_then(|t| t.get("cwd")).and_then(Value::as_str).is_some_and(|c| !c.is_empty())
    {
        return Err(format!("Claude Code MCP server \"{id}\" cannot use a custom working directory. Remove it to use the project directory."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_deserialize() {
        assert!(CLAUDE_CAPABILITIES.steer && !CLAUDE_CAPABILITIES.fork);
        assert_eq!(CLAUDE_MCP_CAPABILITIES.sign_out, Some(true));
    }

    #[test]
    fn mcp_server_validation() {
        let ok = json!({"id":"a-b_1","enabled":true,"transport":{"type":"stdio","command":"x"}});
        assert!(validate_claude_mcp_server(&ok).is_ok());
        assert!(validate_claude_mcp_server(&json!({"id":"a","enabled":false})).is_err());
        assert!(validate_claude_mcp_server(&json!({"id":"a b","enabled":true})).is_err());
        assert!(validate_claude_mcp_server(&json!({"id":"a","enabled":true,"transport":{"type":"stdio","cwd":"/x"}})).is_err());
    }
}
