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

/// WebKitGTK's DMA-BUF renderer is turned off in two cases:
/// - `EGOISTA_SAFE_GFX=1`: cures stale tiles after animations on some GPU stacks (icons garbled
///   until hovered, seen on NVIDIA + Wayland). Measured here it costs about 8x the CPU during
///   animations, which shows as frame lag, so it is not the default.
/// - running as an AppImage (`APPIMAGE` is set): the image carries its own WebKitGTK, built
///   against older graphics libraries than a rolling distribution has, and that mismatch aborts
///   on hybrid Intel + NVIDIA laptops as soon as the window is created.
/// A variable the user set themselves always wins.
fn linux_graphics_workarounds() {
    #[cfg(target_os = "linux")]
    {
        let wanted = std::env::var_os("EGOISTA_SAFE_GFX").is_some() || std::env::var_os("APPIMAGE").is_some();
        if wanted && std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
            // SAFETY: called first thing in `main`, before any other thread exists.
            unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
        }
    }
}
