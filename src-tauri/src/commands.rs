use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;

/// Opens folders and trash off the main thread, which draws the window.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tauri::async_runtime::spawn_blocking(work).await.ok()
}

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
    rx.await.ok().flatten()
}

#[tauri::command]
pub async fn trash(app: AppHandle, path: String) -> bool {
    let data = app.path().app_data_dir().unwrap_or_default();
    let home = app.path().home_dir().unwrap_or_default();
    match trashable(&path, &data, &home) {
        Some(p) => blocking(move || ::trash::delete(p).is_ok()).await.unwrap_or(false),
        None => false,
    }
}

#[tauri::command]
pub async fn reveal(path: String) {
    if Path::new(&path).is_absolute() && !path.contains('\0') {
        let _ = blocking(move || tauri_plugin_opener::reveal_item_in_dir(path).is_ok()).await;
    }
}

/// The folders among what was dropped on the sidebar.
#[tauri::command]
pub async fn dropped_folders(paths: Vec<String>) -> Vec<String> {
    egoista_host::paths::dropped_folder_paths(&paths).await
}

/// Keeps a file the page has no path for (picked with a file input, pasted, or dropped where the
/// system names none), so an agent can read it; its path. The bytes are the request's body.
#[tauri::command]
pub async fn keep_file(app: AppHandle, request: tauri::ipc::Request<'_>) -> Result<String, String> {
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else { return Err("no file".into()) };
    let name = request.headers().get("x-file-name").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let name = percent_encoding::percent_decode_str(name).decode_utf8_lossy().into_owned();
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    // No type: only the page's own pictures are checked by it, and those travel in the message.
    let payload = egoista_host::paths::PastedPayload { name, r#type: String::new(), bytes: bytes.clone() };
    let kept = egoista_host::paths::save_pasted_file(&data, payload).await.map_err(|e| e.to_string())?;
    Ok(kept.to_string_lossy().into_owned())
}

/// Opens the side chat in a window of its own, or brings it forward. Async: building a window
/// from a synchronous command deadlocks on Windows.
#[tauri::command]
pub async fn pop_out(app: AppHandle) {
    if let Err(error) = crate::windows::open_side_chat(&app) {
        tracing::error!("cannot open the side chat's window: {error}");
    }
}

#[tauri::command]
pub fn set_pinned(window: WebviewWindow, pinned: bool) {
    let _ = window.set_always_on_top(pinned);
}

#[derive(serde::Deserialize)]
pub struct Note {
    title: String,
    body: String,
    #[serde(default)]
    tag: String,
}

/// The notifications shown lately: their number, the window that asked, and its own tag for them.
#[derive(Default)]
pub struct Notes {
    last: i32,
    shown: std::collections::VecDeque<(i32, String, String)>,
}

const NOTES_KEPT: usize = 64;

#[tauri::command]
pub fn notify(window: WebviewWindow, notes: State<'_, Mutex<Notes>>, note: Note) {
    let id = {
        let mut notes = notes.lock().unwrap_or_else(|e| e.into_inner());
        notes.last = notes.last.wrapping_add(1);
        let id = notes.last;
        notes.shown.push_back((id, window.label().to_owned(), note.tag));
        if notes.shown.len() > NOTES_KEPT {
            notes.shown.pop_front();
        }
        id
    };
    let _ = window.notification().builder().id(id).title(note.title).body(note.body).show();
}

/// A notification was pressed: its window comes forward and opens what it was about.
pub fn notification_pressed(app: &AppHandle, id: i32) {
    let found = {
        let notes = app.state::<Mutex<Notes>>();
        let mut notes = notes.lock().unwrap_or_else(|e| e.into_inner());
        let at = notes.shown.iter().position(|(shown, ..)| *shown == id);
        at.and_then(|at| notes.shown.remove(at))
    };
    let Some((_, label, tag)) = found else { return };
    if let Some(window) = app.get_webview_window(&label) {
        crate::windows::bring_forward(&window);
        let _ = app.emit_to(label, "shell://notification-click", tag);
    }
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
