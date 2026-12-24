#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    // The MCP stdio bridge is this same executable launched with a flag (no Node script to run).
    if let Some(code) = egoista_proc::mcp_stdio_bridge::bridge_main_if_requested() {
        return code;
    }
    linux_graphics_workarounds();
    use_desktop_path();
    egoista_lib::run();
    std::process::ExitCode::SUCCESS
}

/// An app started from a menu has no login shell's PATH: `~/.local/bin`, Homebrew and npm's global
/// folder are missing, and with them the agents' commands. Everything started from here on (the
/// server, git, gh, terminals) reads this one.
fn use_desktop_path() {
    let path = egoista_proc::desktop_path(None, &Default::default());
    // SAFETY: called in `main` before any other thread exists.
    unsafe { std::env::set_var("PATH", path) };
}

/// WebKitGTK's DMA-BUF renderer is turned off in two cases:
/// - `EGOISTA_SAFE_GFX=1`: cures stale tiles after animations on some GPU stacks (icons garbled
///   until hovered, seen on NVIDIA + Wayland). Measured here it costs about 8x the CPU during
///   animations, which shows as frame lag, so it is not the default.
/// - running as an AppImage (`APPIMAGE` is set) on a machine with NVIDIA next to another GPU:
///   the image carries its own WebKitGTK and graphics libraries, which abort on such laptops as
///   soon as the window is created. With one GPU it stays on: without it the interface drops to
///   about 20 frames a second.
///
/// With it off the interface also drops its costly effects (lib.rs, `data-eg-lite`).
///
/// A variable the user set themselves always wins.
fn linux_graphics_workarounds() {
    #[cfg(target_os = "linux")]
    {
        let wanted = std::env::var_os("EGOISTA_SAFE_GFX").is_some() || (std::env::var_os("APPIMAGE").is_some() && hybrid_nvidia());
        if wanted && std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
            // SAFETY: called first thing in `main`, before any other thread exists.
            unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
        }
    }
}

/// An NVIDIA card together with another vendor's (the usual dual-GPU laptop), as the kernel
/// lists them.
#[cfg(target_os = "linux")]
fn hybrid_nvidia() -> bool {
    const NVIDIA: &str = "0x10de";
    let Ok(cards) = std::fs::read_dir("/sys/class/drm") else { return false };
    let vendors: Vec<String> = cards
        .flatten()
        .filter_map(|card| std::fs::read_to_string(card.path().join("device/vendor")).ok())
        .map(|vendor| vendor.trim().to_owned())
        .collect();
    vendors.iter().any(|v| v == NVIDIA) && vendors.iter().any(|v| v != NVIDIA)
}
