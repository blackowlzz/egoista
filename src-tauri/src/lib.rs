//! Tauri shell: replaces Electron's main process (`apps/desktop/src/main.ts`).
//! The renderer is the unchanged React interface; `bridge.js` recreates `window.yolren`.
mod commands;
#[cfg(debug_assertions)]
mod debug_eval;
mod host_link;
mod server_supervisor;

use tauri::{Emitter, Manager, WindowEvent};

pub fn run() {
    // The host's request handlers are big nested futures (git, files, terminals); a debug build
    // overflowed tokio's default 2 MiB worker stacks on them (segfault when opening a folder).
    match tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build() {
        Ok(runtime) => {
            let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(runtime));
            tauri::async_runtime::set(runtime.handle().clone());
        }
        Err(error) => eprintln!("cannot build the async runtime with a larger stack: {error}"),
    }
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .manage(host_link::HostLink::default())
        .manage(server_supervisor::ServerSupervisor::default())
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
            #[cfg(debug_assertions)]
            debug_eval::debug_log,
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::Resized(_) = event {
                let _ = window.emit("shell://maximized", window.is_maximized().unwrap_or(false));
                let _ = window.emit("shell://fullscreen", window.is_fullscreen().unwrap_or(false));
            }
        })
        .setup(|app| {
            #[cfg(debug_assertions)]
            debug_eval::watch(app.handle().clone());
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                handle.state::<server_supervisor::ServerSupervisor>().start(&handle).await;
            });
            // SIGTERM / SIGINT (a service manager, Ctrl+C in a terminal) must stop the sidecar too:
            // the window-close path below does not run for a signal.
            #[cfg(unix)]
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    use tokio::signal::unix::{SignalKind, signal};
                    let (Ok(mut term), Ok(mut int)) =
                        (signal(SignalKind::terminate()), signal(SignalKind::interrupt()))
                    else {
                        return;
                    };
                    tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
                    handle.exit(0); // runs RunEvent::ExitRequested -> stops the server and terminals
                });
            }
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
                tauri::async_runtime::block_on(app.state::<server_supervisor::ServerSupervisor>().stop());
                egoista_proc::stop_unfinished_trees();
            }
        });
}
