//! Debug builds only: drive the webview from outside. When `EGOISTA_EVAL_FILE` is set, every
//! change to that file is evaluated in the main window; the page answers with
//! `__TAURI__.core.invoke('debug_log', { msg })`, which is appended to `<file>.log`.
use std::{fs, path::PathBuf, time::Duration};
use tauri::{AppHandle, Manager};

#[tauri::command]
pub fn debug_log(msg: String) {
    if let Some(file) = std::env::var_os("EGOISTA_EVAL_FILE") {
        let mut log = PathBuf::from(file).into_os_string();
        log.push(".log");
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = writeln!(f, "{msg}");
        }
    }
}

pub fn watch(app: AppHandle) {
    let Some(file) = std::env::var_os("EGOISTA_EVAL_FILE").map(PathBuf::from) else { return };
    std::thread::spawn(move || {
        let mut seen = None;
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let Ok(modified) = fs::metadata(&file).and_then(|m| m.modified()) else { continue };
            if seen == Some(modified) {
                continue;
            }
            seen = Some(modified);
            if let (Ok(js), Some(window)) = (fs::read_to_string(&file), app.get_webview_window("main")) {
                let _ = window.eval(&js);
            }
        }
    });
}
