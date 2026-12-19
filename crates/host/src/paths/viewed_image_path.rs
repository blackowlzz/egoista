//! Which image file a chat may show: one inside the app's own paste folder, named by its leaf,
//! or one the user picked or dropped in this session (a grant from native intake only, never
//! from a path the window merely names).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::project_file_path::{inside, plain};

/// Files the user picked or dropped, by the path they came with and where it led then.
#[derive(Debug, Default)]
pub struct PickedImagePaths {
    paths: Mutex<HashMap<String, PathBuf>>,
}

fn real_file(path: &Path) -> Option<PathBuf> {
    let resolved = plain(std::fs::canonicalize(path).ok()?);
    std::fs::metadata(&resolved).ok()?.is_file().then_some(resolved)
}

impl PickedImagePaths {
    pub fn new() -> Self {
        PickedImagePaths::default()
    }

    /// Grants a picked or dropped file (never a folder).
    pub fn authorize(&self, file_path: &str) {
        if !Path::new(file_path).is_absolute() {
            return;
        }
        // A picker result can disappear before it is registered.
        if let Some(resolved) = real_file(Path::new(file_path)) {
            self.paths.lock().unwrap_or_else(|e| e.into_inner()).insert(file_path.to_owned(), resolved);
        }
    }

    /// A granted file, only while it still leads where it did when granted.
    pub fn resolve(&self, reference: &str) -> Option<PathBuf> {
        let authorized = self.paths.lock().unwrap_or_else(|e| e.into_inner()).get(reference).cloned()?;
        let resolved = real_file(Path::new(reference))?;
        (resolved == authorized).then_some(resolved)
    }
}

fn win32_absolute(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.starts_with(['/', '\\']) || (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\'))
}

/// Normalizes a relative reference as `path.normalize` does on this computer.
fn normalize(reference: &str) -> String {
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let mut parts: Vec<&str> = Vec::new();
    for part in reference.split(separators) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() { ".".to_owned() } else { parts.join(std::path::MAIN_SEPARATOR_STR) }
}

/// Resolves an image a transcript names: a picked file by its absolute path (with a grant), or
/// a leaf name inside one of the paste folders (durable first, then the legacy one).
pub fn viewed_image_path(reference: &str, pasted_roots: &[PathBuf], picked: Option<&PickedImagePaths>) -> Option<PathBuf> {
    if reference.is_empty() || reference.encode_utf16().count() > 32_768 || reference.contains('\0') {
        return None;
    }
    if win32_absolute(reference) {
        return picked?.resolve(reference);
    }
    let reference = normalize(reference);
    let leaf = Path::new(&reference).file_name().map(|n| n.to_string_lossy().into_owned());
    if leaf.as_deref() != Some(reference.as_str()) {
        return None;
    }
    pasted_roots.iter().find_map(|root| confined_file(root, &root.join(&reference)))
}

fn confined_file(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let resolved_root = plain(std::fs::canonicalize(root).ok()?);
    let resolved = real_file(candidate)?;
    inside(&resolved_root, &resolved).then_some(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: tempfile::TempDir,
        pasted: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let pasted = root.path().join("TasteCode").join("pasted-files");
        std::fs::create_dir_all(&pasted).unwrap();
        Fixture { root, pasted }
    }

    fn text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn real(path: &Path) -> Option<PathBuf> {
        Some(std::fs::canonicalize(path).unwrap())
    }

    #[test]
    fn renews_only_native_picked_external_images() {
        let f = fixture();
        let picked = f.root.path().join("picked.png");
        let private = f.root.path().join("private.png");
        std::fs::write(&picked, "picked").unwrap();
        std::fs::write(&private, "private").unwrap();
        let grants = PickedImagePaths::new();
        grants.authorize(&text(&picked));
        for _ in 0..2 {
            assert_eq!(viewed_image_path(&text(&picked), std::slice::from_ref(&f.pasted), Some(&grants)), real(&picked));
        }
        assert_eq!(viewed_image_path(&text(&private), std::slice::from_ref(&f.pasted), Some(&grants)), None);
        assert_eq!(viewed_image_path(&text(&picked), std::slice::from_ref(&f.pasted), Some(&PickedImagePaths::new())), None);
    }

    #[test]
    fn does_not_widen_picked_file_grants_to_directories_or_siblings() {
        let f = fixture();
        let picked = f.root.path().join("picked.png");
        let private = f.root.path().join("private.png");
        std::fs::write(&picked, "picked").unwrap();
        std::fs::write(&private, "private").unwrap();
        let grants = PickedImagePaths::new();
        grants.authorize(&text(&picked));
        grants.authorize(&text(f.root.path()));
        let roots = std::slice::from_ref(&f.pasted);
        assert_eq!(viewed_image_path(&text(&picked), roots, Some(&grants)), real(&picked));
        assert_eq!(viewed_image_path(&text(f.root.path()), roots, Some(&grants)), None);
        assert_eq!(viewed_image_path(&text(&private), roots, Some(&grants)), None);
    }

    #[cfg(unix)]
    #[test]
    fn does_not_widen_picked_file_grants_to_retargeted_symlinks() {
        let f = fixture();
        let picked = f.root.path().join("picked.png");
        let private = f.root.path().join("private.png");
        let link = f.root.path().join("selected.png");
        std::fs::write(&picked, "picked").unwrap();
        std::fs::write(&private, "private").unwrap();
        std::os::unix::fs::symlink(&picked, &link).unwrap();
        let grants = PickedImagePaths::new();
        grants.authorize(&text(&link));
        let roots = std::slice::from_ref(&f.pasted);
        assert_eq!(viewed_image_path(&text(&link), roots, Some(&grants)), real(&picked));
        assert_eq!(viewed_image_path(&text(&private), roots, Some(&grants)), None);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&private, &link).unwrap();
        assert_eq!(viewed_image_path(&text(&link), roots, Some(&grants)), None);
    }

    #[test]
    fn reads_durable_attachments_and_falls_back_to_the_legacy_folder() {
        let f = fixture();
        let durable = f.root.path().join("app-data").join("pasted-files");
        std::fs::create_dir_all(&durable).unwrap();
        std::fs::write(durable.join("new.png"), "new").unwrap();
        std::fs::write(f.pasted.join("old.png"), "old").unwrap();
        let roots = [durable.clone(), f.pasted.clone()];
        assert_eq!(viewed_image_path("new.png", &roots, None), real(&durable.join("new.png")));
        assert_eq!(viewed_image_path("old.png", &roots, None), real(&f.pasted.join("old.png")));
        assert_eq!(viewed_image_path("../old.png", &roots, None), None);
    }

    #[test]
    fn rejects_absolute_paths_and_traversal_that_leave_the_paste_folder() {
        let f = fixture();
        let outside = f.root.path().join("outside.png");
        std::fs::write(&outside, "private").unwrap();
        let roots = std::slice::from_ref(&f.pasted);
        assert_eq!(viewed_image_path(&text(&outside), roots, None), None);
        assert_eq!(viewed_image_path("../outside.png", roots, None), None);
        std::fs::write(f.pasted.join("uuid-pasted.png"), "pasted").unwrap();
        assert_eq!(viewed_image_path("uuid-pasted.png", roots, None), real(&f.pasted.join("uuid-pasted.png")));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_that_leaves_the_paste_folder() {
        let f = fixture();
        let outside = f.root.path().join("outside.png");
        std::fs::write(&outside, "private").unwrap();
        std::os::unix::fs::symlink(&outside, f.pasted.join("linked.png")).unwrap();
        assert_eq!(viewed_image_path("linked.png", std::slice::from_ref(&f.pasted), None), None);
    }
}
