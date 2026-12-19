#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    // The MCP stdio bridge is this same executable launched with a flag (no Node script to run).
    if let Some(code) = egoista_proc::mcp_stdio_bridge::bridge_main_if_requested() {
        return code;
    }
    egoista_lib::run();
    std::process::ExitCode::SUCCESS
}
