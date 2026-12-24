//! The app's windows: the main one and the side chat's. Both load the same interface.
use std::{collections::HashMap, sync::Mutex};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Window};

pub const MAIN: &str = "main";
pub const SIDE_CHAT: &str = "side-chat";

/// Runs before the page's own scripts: the bridge, the token of the server this app started, and
/// a mark when WebKitGTK draws without the GPU (main.rs), so the stylesheets leave out the
/// effects that cost a frame each (styles/features/motion.css).
fn start_script(app: &AppHandle) -> String {
    let server = app.state::<crate::server_supervisor::ServerSupervisor>();
    let token = serde_json::to_string(&server.token()).unwrap_or_else(|_| "null".into());
    let lite = std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some_and(|v| v != "0");
    let bridge = include_str!("bridge.js");
    format!("((SERVER_TOKEN, LITE) => {{\n{bridge}\n}})({token}, {lite})")
}

pub fn open_main(app: &AppHandle) -> tauri::Result<()> {
    // Created here, not from config alone, so the bridge runs before the page's own scripts.
    let config = app.config().app.windows[0].clone();
    build(app, WebviewWindowBuilder::from_config(app, &config)?)
}

pub fn open_side_chat(app: &AppHandle) -> tauri::Result<()> {
    if let Some(window) = app.get_webview_window(SIDE_CHAT) {
        bring_forward(&window);
        return Ok(());
    }
    let url = WebviewUrl::App("index.html#side-chat".into());
    let builder = WebviewWindowBuilder::new(app, SIDE_CHAT, url)
        .title("Side chat")
        .inner_size(400.0, 620.0)
        .min_inner_size(320.0, 400.0)
        .decorations(false);
    build(app, builder)
}

fn build(app: &AppHandle, builder: WebviewWindowBuilder<'_, tauri::Wry, AppHandle>) -> tauri::Result<()> {
    let window = builder
        .initialization_script(start_script(app))
        // Tauri's own handler keeps dropped files from the page, which handles them itself.
        .disable_drag_drop_handler()
        .build()?;
    #[cfg(target_os = "linux")]
    tell_dragged_paths(&window)?;
    #[cfg(not(target_os = "linux"))]
    let _ = window;
    Ok(())
}

/// Shows a window that may be minimised or behind others.
pub fn bring_forward(window: &WebviewWindow) {
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

/// A page cannot see where dropped files are on disk. WebKitGTK reads their addresses while the
/// drag is still over the window; the same reading tells the page, before its `drop` event.
#[cfg(target_os = "linux")]
fn tell_dragged_paths(window: &WebviewWindow) -> tauri::Result<()> {
    use gtk::prelude::*;
    /// WebKitGTK's number for a drag's list of addresses.
    const URI_LIST: u32 = 2;
    let target = window.clone();
    window.with_webview(move |webview| {
        webview.inner().connect_drag_data_received(move |_, _, _, _, data, info, _| {
            if info != URI_LIST {
                return;
            }
            let paths: Vec<String> = data
                .uris()
                .iter()
                .filter_map(|uri| gtk::glib::filename_from_uri(uri).ok())
                .map(|(path, _)| path.to_string_lossy().into_owned())
                .collect();
            let _ = target.emit_to(target.label(), "shell://dragged", paths);
        });
    })
}

/// What each window was last told about itself: (maximised, full screen).
#[derive(Default)]
pub struct Frames(Mutex<HashMap<String, (bool, bool)>>);

impl Frames {
    pub fn forget(&self, label: &str) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(label);
    }
}

/// Tells the page when its window became maximised or full screen, or stopped being so. A resize
/// by hand comes here for every step and says nothing.
pub fn frame_changed(window: &Window) {
    let now = (window.is_maximized().unwrap_or(false), window.is_fullscreen().unwrap_or(false));
    let frames = window.state::<Frames>();
    let before = frames.0.lock().unwrap_or_else(|e| e.into_inner()).insert(window.label().to_owned(), now);
    if before.map(|b| b.0) != Some(now.0) {
        let _ = window.emit_to(window.label(), "shell://maximized", now.0);
    }
    if before.map(|b| b.1) != Some(now.1) {
        let _ = window.emit_to(window.label(), "shell://fullscreen", now.1);
    }
}
