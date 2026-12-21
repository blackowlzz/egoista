#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    // The MCP stdio bridge is this same executable launched with a flag (no Node script to run).
    if let Some(code) = egoista_proc::mcp_stdio_bridge::bridge_main_if_requested() {
        return code;
    }
    linux_graphics_workarounds();
    egoista_lib::run();
    std::process::ExitCode::SUCCESS
}

/// Opt-in: `EGOISTA_SAFE_GFX=1` turns off WebKitGTK's DMA-BUF renderer, which cures stale tiles
/// after animations on some GPU stacks (icons garbled until hovered, seen on NVIDIA + Wayland).
/// It is not the default: measured here it costs about 8x the CPU during animations, which shows
/// as frame lag. A variable the user set themselves always wins.
fn linux_graphics_workarounds() {
    #[cfg(target_os = "linux")]
    if std::env::var_os("EGOISTA_SAFE_GFX").is_some() && std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        // SAFETY: called first thing in `main`, before any other thread exists.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }
}
