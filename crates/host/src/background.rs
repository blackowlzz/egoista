//! The picture behind the New chat page (Settings › Appearance › Background), kept in the
//! app's own data folder as `background.png`, `background.jpeg` or `background.webp`: the bytes
//! the window sent, after it scaled the user's file down. Only a PNG, JPEG or WebP data URL of
//! at most `BACKGROUND_PICTURE_MAX` characters whose bytes start like that kind of picture is
//! kept; anything else is refused and the kept picture stays. Without a folder nothing is
//! written and the picture lives as long as the host.

use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::Value;
use tokio::sync::watch;

use crate::profile::{base64_lenient, has_magic, picture_pattern, write_private};

/// The longest picture (data URL characters) the host keeps.
pub const BACKGROUND_PICTURE_MAX: usize = 8_000_000;
const KINDS: [&str; 3] = ["png", "jpeg", "webp"];
/// The bytes of the longest data URL kept, with room for its header.
const FILE_MAX: u64 = BACKGROUND_PICTURE_MAX.div_ceil(4) as u64 * 3;

fn kind_of(bytes: &[u8]) -> Option<&'static str> {
    KINDS.into_iter().find(|kind| has_magic(kind, bytes))
}

/// The picture's kind and bytes, when `value` is a picture the host may keep.
pub fn background_of(value: &Value) -> Option<(&'static str, Vec<u8>)> {
    let text = value.as_str()?;
    if text.len() > BACKGROUND_PICTURE_MAX {
        return None;
    }
    let found = picture_pattern().captures(text)?;
    let bytes = base64_lenient(&found[2]);
    let kind = kind_of(&bytes)?;
    (kind == &found[1]).then_some((kind, bytes))
}

fn url_of(kind: &str, bytes: &[u8]) -> String {
    format!("data:image/{kind};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// The kept picture; every watcher hears every change.
pub struct BackgroundStore {
    folder: Option<PathBuf>,
    kept: watch::Sender<Option<String>>,
}

impl BackgroundStore {
    pub fn new(folder: Option<PathBuf>) -> Self {
        let loaded = folder.as_deref().and_then(load);
        BackgroundStore { folder, kept: watch::Sender::new(loaded) }
    }

    fn file_of(&self, kind: &str) -> Option<PathBuf> {
        self.folder.as_ref().map(|f| f.join(format!("background.{kind}")))
    }

    /// The kept picture as a data URL.
    pub fn load(&self) -> Option<String> {
        self.kept.borrow().clone()
    }

    /// Keeps `value` when it is a picture, removes the kept one for null; says whether it
    /// changed anything.
    pub fn save(&self, value: &Value) -> bool {
        if value.is_null() {
            self.clear(None);
            self.kept.send_replace(None);
            return true;
        }
        let Some((kind, bytes)) = background_of(value) else { return false };
        if let (Some(folder), Some(file)) = (&self.folder, self.file_of(kind)) {
            match write_private(folder, &file, &bytes) {
                Ok(()) => self.clear(Some(kind)),
                Err(error) => tracing::warn!("[host] could not save the background picture: {error}"),
            }
        }
        self.kept.send_replace(value.as_str().map(str::to_owned));
        true
    }

    /// Removes every kept file but `except`'s.
    fn clear(&self, except: Option<&str>) {
        for kind in KINDS {
            if Some(kind) == except {
                continue;
            }
            if let Some(file) = self.file_of(kind)
                && let Err(error) = std::fs::remove_file(&file)
                    && error.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!("[host] could not remove the background picture: {error}");
                    }
        }
    }

    /// The picture now and after every change.
    pub fn watch(&self) -> watch::Receiver<Option<String>> {
        self.kept.subscribe()
    }
}

fn load(folder: &Path) -> Option<String> {
    for kind in KINDS {
        let file = folder.join(format!("background.{kind}"));
        let Ok(meta) = std::fs::metadata(&file) else { continue };
        if meta.len() > FILE_MAX {
            continue;
        }
        let Ok(bytes) = std::fs::read(&file) else { continue };
        if kind_of(&bytes) == Some(kind) {
            return Some(url_of(kind, &bytes));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PNG: [u8; 16] = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82];
    const JPEG: [u8; 10] = [0xff, 0xd8, 0xff, 0xe0, 0, 16, 74, 70, 73, 70];

    fn webp() -> Vec<u8> {
        [b"RIFF".as_slice(), &[1, 0, 0, 0], b"WEBPVP8 "].concat()
    }

    fn url(kind: &str, bytes: &[u8]) -> Value {
        json!(url_of(kind, bytes))
    }

    #[test]
    fn is_a_png_jpeg_or_webp_data_url_whose_bytes_are_one() {
        assert_eq!(background_of(&url("png", &PNG)).map(|p| p.0), Some("png"));
        assert_eq!(background_of(&url("jpeg", &JPEG)).map(|p| p.0), Some("jpeg"));
        assert_eq!(background_of(&url("webp", &webp())).map(|p| p.1), Some(webp()));
    }

    #[test]
    fn is_never_an_svg_a_lying_type_an_address_a_script_or_too_big() {
        assert_eq!(background_of(&url("svg+xml", b"<svg/>")), None);
        assert_eq!(background_of(&url("jpeg", &PNG)), None);
        assert_eq!(background_of(&url("gif", b"GIF89a")), None);
        assert_eq!(background_of(&json!("https://example.com/sky.png")), None);
        assert_eq!(background_of(&json!("file:///C:/sky.png")), None);
        assert_eq!(background_of(&json!(format!("{}<script>", url_of("png", &PNG)))), None);
        assert_eq!(background_of(&json!(42)), None);
        let huge = [PNG.as_slice(), &vec![0; BACKGROUND_PICTURE_MAX]].concat();
        assert_eq!(background_of(&url("png", &huge)), None);
    }

    #[test]
    fn has_no_picture_when_nothing_was_kept_or_the_file_is_broken() {
        let at = tempfile::tempdir().unwrap();
        assert_eq!(BackgroundStore::new(Some(at.path().to_owned())).load(), None);
        std::fs::write(at.path().join("background.png"), "not a picture").unwrap();
        assert_eq!(BackgroundStore::new(Some(at.path().to_owned())).load(), None);
    }

    #[test]
    fn copies_the_picture_into_its_folder_and_reads_it_back_after_a_restart() {
        let at = tempfile::tempdir().unwrap();
        assert!(BackgroundStore::new(Some(at.path().to_owned())).save(&url("webp", &webp())));
        assert_eq!(std::fs::read(at.path().join("background.webp")).unwrap(), webp());
        assert_eq!(BackgroundStore::new(Some(at.path().to_owned())).load(), Some(url_of("webp", &webp())));
    }

    #[test]
    fn keeps_one_picture_a_new_one_replaces_the_old_file() {
        let at = tempfile::tempdir().unwrap();
        let store = BackgroundStore::new(Some(at.path().to_owned()));
        store.save(&url("png", &PNG));
        store.save(&url("jpeg", &JPEG));
        let names: Vec<_> = std::fs::read_dir(at.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec!["background.jpeg"]);
        assert_eq!(BackgroundStore::new(Some(at.path().to_owned())).load(), Some(url_of("jpeg", &JPEG)));
    }

    #[test]
    fn removes_the_file_for_null_and_it_stays_gone_after_a_restart() {
        let at = tempfile::tempdir().unwrap();
        let store = BackgroundStore::new(Some(at.path().to_owned()));
        store.save(&url("png", &PNG));
        assert!(store.save(&Value::Null));
        assert_eq!(store.load(), None);
        assert!(!at.path().join("background.png").exists());
        assert_eq!(BackgroundStore::new(Some(at.path().to_owned())).load(), None);
    }

    #[test]
    fn refuses_what_is_not_a_picture_and_keeps_the_one_it_has() {
        let at = tempfile::tempdir().unwrap();
        let store = BackgroundStore::new(Some(at.path().to_owned()));
        store.save(&url("png", &PNG));
        assert!(!store.save(&json!("https://example.com/sky.png")));
        assert_eq!(store.load(), Some(url_of("png", &PNG)));
    }

    #[test]
    fn tells_every_window_that_watches() {
        let store = BackgroundStore::new(None);
        let mut watcher = store.watch();
        assert_eq!(*watcher.borrow_and_update(), None);
        store.save(&url("png", &PNG));
        assert_eq!(*watcher.borrow_and_update(), Some(url_of("png", &PNG)));
        store.save(&Value::Null);
        assert_eq!(*watcher.borrow_and_update(), None);
        assert_eq!(store.load(), None);
    }
}
