//! Tauri shell: replaces Electron's main process (`apps/desktop/src/main.ts`).
//! The renderer is the unchanged React interface; `bridge.js` recreates `window.yolren`.
mod commands;
mod host_link;

use tauri::{Emitter, Manager, WindowEvent};

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .manage(host_link::HostLink::default())
        .invoke_handler(tauri::generate_handler![
            commands::open_folder,
            commands::trash,
            commands::reveal,
            commands::pop_out,
            commands::set_pinned,
            commands::notify,
            commands::set_theme,
            commands::frame_minimize,
            commands::frame_toggle_maximize,
            commands::frame_close,
            commands::set_zoom,
            host_link::host_connect,
            host_link::host_post,
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::Resized(_) = event {
                let _ = window.emit("shell://maximized", window.is_maximized().unwrap_or(false));
                let _ = window.emit("shell://fullscreen", window.is_fullscreen().unwrap_or(false));
            }
        })
        .setup(|app| {
            // Created here, not from config alone, so the bridge runs before the page's own scripts.
            let cfg = app.config().app.windows[0].clone();
            tauri::WebviewWindowBuilder::from_config(app.handle(), &cfg)?
                .initialization_script(include_str!("bridge.js"))
                .build()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building egoista")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { .. } = event {
                let link = app.state::<host_link::HostLink>();
                tauri::async_runtime::block_on(link.shutdown());
                egoista_proc::stop_unfinished_trees();
            }
        });
}
