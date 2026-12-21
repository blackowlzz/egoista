use std::path::{Component, Path, PathBuf};
use tauri::{AppHandle, Manager, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;

/// Port of `trashablePath` in `luneri-ipc.ts`: absolute, not a root, not the home folder or
/// anything that holds it, nothing of the app's own data.
pub fn trashable(path: &str, protected: &Path, home: &Path) -> Option<PathBuf> {
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    let p = Path::new(path);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    if p.parent().is_none() || p.components().count() <= 1 {
        return None;
    }
    let within = |parent: &Path, child: &Path| child.starts_with(parent);
    if within(protected, p) || within(p, protected) || within(p, home) {
        return None;
    }
    Some(p.to_path_buf())
}

#[tauri::command]
pub async fn open_folder(app: AppHandle) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog().file().pick_folder(move |f| {
        let _ = tx.send(f.map(|p| p.to_string()));
    });
    let picked = rx.await.ok().flatten();
    eprintln!("[open_folder] picked: {picked:?}");
    picked
}

#[tauri::command]
pub fn trash(app: AppHandle, path: String) -> bool {
    let data = app.path().app_data_dir().unwrap_or_default();
    let home = app.path().home_dir().unwrap_or_default();
    match trashable(&path, &data, &home) {
        Some(p) => ::trash::delete(p).is_ok(),
        None => false,
    }
}

#[tauri::command]
pub fn reveal(app: AppHandle, path: String) {
    if Path::new(&path).is_absolute() && !path.contains('\0') {
        let _ = tauri_plugin_opener::reveal_item_in_dir(path);
        let _ = app;
    }
}

#[tauri::command]
pub fn pop_out() {}

#[tauri::command]
pub fn set_pinned(window: WebviewWindow, pinned: bool) {
    let _ = window.set_always_on_top(pinned);
}

#[derive(serde::Deserialize)]
pub struct Note {
    title: String,
    body: String,
}

#[tauri::command]
pub fn notify(app: AppHandle, note: Note) {
    let _ = app.notification().builder().title(note.title).body(note.body).show();
}

#[tauri::command]
pub fn set_theme(window: WebviewWindow, source: String) -> bool {
    let theme = match source.as_str() {
        "light" => Some(tauri::Theme::Light),
        "dark" => Some(tauri::Theme::Dark),
        _ => None,
    };
    let _ = window.set_theme(theme);
    matches!(window.theme(), Ok(tauri::Theme::Dark))
}

#[tauri::command]
pub fn frame_minimize(window: WebviewWindow) {
    let _ = window.minimize();
}

#[tauri::command]
pub fn frame_toggle_maximize(window: WebviewWindow) {
    let _ = if window.is_maximized().unwrap_or(false) { window.unmaximize() } else { window.maximize() };
}

#[tauri::command]
pub fn frame_close(window: WebviewWindow) {
    let _ = window.close();
}

#[tauri::command]
pub fn set_zoom(window: WebviewWindow, factor: f64) {
    if factor.is_finite() && (0.25..=5.0).contains(&factor) {
        let _ = window.set_zoom(factor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trash_guard() {
        let data = Path::new("/home/u/.local/share/egoista");
        let home = Path::new("/home/u");
        assert!(trashable("/home/u/proj/a.txt", data, home).is_some());
        assert!(trashable("/", data, home).is_none());
        assert!(trashable("/home/u", data, home).is_none());
        assert!(trashable("/home", data, home).is_none());
        assert!(trashable("/home/u/.local/share/egoista/db", data, home).is_none());
        assert!(trashable("rel/path", data, home).is_none());
        assert!(trashable("/home/u/proj/../x", data, home).is_none());
    }
}
