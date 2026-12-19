//! Claude Code engine (port of `packages/adapter-claude-code`). There is no Rust SDK, so
//! [`cli_runtime`] speaks the `claude` CLI's stream-json control protocol directly.
pub mod account_home;
pub mod api_error;
pub mod attached_files;
pub mod auth;
pub mod capabilities;
pub mod cron;
pub mod discovery;
pub mod history;
pub mod history_items;
pub mod inline_data;
pub mod inventory;
pub mod limits;
pub mod live_sessions;
pub mod local_commands;
pub mod mcp;
pub mod mcp_auth;
pub mod mcp_bootstrap;
pub mod session_copy;
pub mod subagents;
pub mod updates;
pub mod usage_history;
pub mod watch_paths;
// Written by the lead:
pub mod adapter;
pub mod cli_runtime;
pub mod events;
pub mod models;
pub mod tasks;
pub mod permission_mode;
#[cfg(test)]
mod adapter_tests;
