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

/// WebKitGTK leaves stale tiles after animations on some GPU stacks (seen on NVIDIA + Wayland:
/// icons draw garbled until hovered). Its DMA-BUF renderer is the usual cause; turn it off unless
/// the user set the variable themselves. `EGOISTA_SAFE_GFX=1` also turns GPU compositing off.
fn linux_graphics_workarounds() {
    #[cfg(target_os = "linux")]
    {
        let set = |key: &str| {
            if std::env::var_os(key).is_none() {
                // SAFETY: called first thing in `main`, before any other thread exists.
                unsafe { std::env::set_var(key, "1") };
            }
        };
        set("WEBKIT_DISABLE_DMABUF_RENDERER");
        if std::env::var_os("EGOISTA_SAFE_GFX").is_some() {
            set("WEBKIT_DISABLE_COMPOSITING_MODE");
        }
    }
}
