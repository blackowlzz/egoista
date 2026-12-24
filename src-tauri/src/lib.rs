//! Tauri shell: replaces Electron's main process (`apps/desktop/src/main.ts`).
//! The renderer is the unchanged React interface; `bridge.js` recreates `window.yolren`.
mod commands;
#[cfg(debug_assertions)]
mod debug_eval;
mod host_link;
mod server_supervisor;
mod windows;

use std::sync::Mutex;
use tauri::{Manager, WindowEvent};
use tauri_plugin_notification::NotificationExt;

/// What the app logs goes to stderr: warnings and the server's own lines. `RUST_LOG` overrides.
fn start_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,egoista_lib=info,server=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
}

pub fn run() {
    start_logging();
    // The host's request handlers are big nested futures (git, files, terminals); a debug build
    // overflowed tokio's default 2 MiB worker stacks on them (segfault when opening a folder).
    match tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build() {
        Ok(runtime) => {
            let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(runtime));
            tauri::async_runtime::set(runtime.handle().clone());
        }
        Err(error) => tracing::error!("cannot build the async runtime with a larger stack: {error}"),
    }
    let builder = tauri::Builder::default();
    // Two copies would fight over the data folder and the server's port: a second launch shows the
    // first one's window. Not in debug builds, so one can run beside the installed app.
    #[cfg(not(debug_assertions))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
        if let Some(window) = app.get_webview_window(windows::MAIN) {
            windows::bring_forward(&window);
        }
    }));
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .manage(server_supervisor::ServerSupervisor::new())
        .manage(Mutex::new(commands::Notes::default()))
        .manage(windows::Frames::default())
        .invoke_handler(tauri::generate_handler![
            commands::open_folder,
            commands::trash,
            commands::reveal,
            commands::dropped_folders,
            commands::keep_file,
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
            server_supervisor::server_listening,
            server_supervisor::server_failure,
            server_supervisor::server_retry,
            #[cfg(debug_assertions)]
            debug_eval::debug_log,
        ])
        .on_window_event(|window, event| match event {
            WindowEvent::Resized(_) => windows::frame_changed(window),
            WindowEvent::Destroyed => {
                let app = window.app_handle();
                app.state::<windows::Frames>().forget(window.label());
                app.state::<host_link::HostLink>().window_closed(window.label());
                // The side chat belongs to the main window; alone it would keep the app running.
                if window.label() == windows::MAIN
                    && let Some(side) = app.get_webview_window(windows::SIDE_CHAT)
                {
                    let _ = side.close();
                }
            }
            _ => {}
        })
        .setup(|app| {
            #[cfg(debug_assertions)]
            debug_eval::watch(app.handle().clone());
            // Before the window: its page connects to the host as soon as it loads.
            app.manage(host_link::HostLink::new(app.path().app_data_dir().ok()));
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                handle.state::<server_supervisor::ServerSupervisor>().run(&handle).await;
            });
            let handle = app.handle().clone();
            app.notification().on_action(move |action| {
                if let Some(id) = action.notification().map(|n| n.id()) {
                    commands::notification_pressed(&handle, id);
                }
            })?;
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
            windows::open_main(app.handle())?;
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
