//! The user's name and picture for the profile page, kept in the app's own data folder as
//! `profile.json`: `{ "name": string, "picture"?: data URL }`. The picture is what the page's
//! crop sheet drew from a file the user picked, so it's never fetched from anywhere; only a
//! PNG, JPEG or WebP data URL of at most `PICTURE_MAX` characters whose bytes start like that
//! kind of picture is kept. Without a folder nothing is written and the profile lives as long
//! as the host.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

pub const NAME_MAX: usize = 60;
pub const PICTURE_MAX: usize = 600_000;
const FILE_MAX: usize = PICTURE_MAX + 4_096;

/// A picture data URL: its kind and its base64.
pub(crate) fn picture_pattern() -> &'static Regex {
    static PICTURE: OnceLock<Regex> = OnceLock::new();
    PICTURE.get_or_init(|| Regex::new(r"^data:image/(png|jpeg|webp);base64,([A-Za-z0-9+/]+={0,2})$").expect("pattern"))
}

/// Whether `bytes` start like a picture of `kind`.
pub(crate) fn has_magic(kind: &str, bytes: &[u8]) -> bool {
    match kind {
        "png" => bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]),
        "jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

/// Decodes base64 as node's `Buffer.from(…, 'base64')` does: leniently, stopping at bad input.
pub(crate) fn base64_lenient(text: &str) -> Vec<u8> {
    let trimmed = text.trim_end_matches('=');
    let whole = trimmed.len() / 4 * 4;
    let mut bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(&trimmed[..whole]).unwrap_or_default();
    let rest = &trimmed[whole..];
    if rest.len() >= 2
        && let Ok(tail) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(rest) {
            bytes.extend(tail);
        }
    bytes
}

/// A picture the profile may keep.
pub fn picture_of(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.len() > PICTURE_MAX {
        return None;
    }
    let found = picture_pattern().captures(text)?;
    let head: String = found[2].chars().take(24).collect();
    has_magic(&found[1], &base64_lenient(&head)).then(|| text.to_owned())
}

/// The user's name and picture.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
}

/// Whatever was sent or read, as a profile: a tidy name, and a picture only when it's one.
pub fn profile_of(value: &Value) -> Profile {
    let name = match value.get("name") {
        Some(Value::String(name)) => {
            let tidy = name.split_whitespace().collect::<Vec<_>>().join(" ");
            crate::cut(&tidy, NAME_MAX)
        }
        _ => String::new(),
    };
    Profile { name, picture: value.get("picture").and_then(picture_of) }
}

/// Writes `bytes` to `file` through a temporary file beside it, readable only by the user.
pub(crate) fn write_private(folder: &Path, file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    let temporary = PathBuf::from(format!("{}.{}.tmp", file.display(), std::process::id()));
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        options.open(&temporary)?.write_all(bytes)?;
        std::fs::rename(&temporary, file)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// The profile, kept in a folder; every watcher hears every change.
pub struct ProfileStore {
    file: Option<PathBuf>,
    folder: Option<PathBuf>,
    kept: watch::Sender<Profile>,
}

impl ProfileStore {
    pub fn new(folder: Option<PathBuf>) -> Self {
        let file = folder.as_ref().map(|f| f.join("profile.json"));
        let loaded = file.as_deref().map(load).unwrap_or_default();
        ProfileStore { file, folder, kept: watch::Sender::new(loaded) }
    }

    pub fn load(&self) -> Profile {
        self.kept.borrow().clone()
    }

    pub fn save(&self, value: &Value) {
        let profile = profile_of(value);
        if let (Some(folder), Some(file)) = (&self.folder, &self.file) {
            let text = serde_json::to_vec(&profile).unwrap_or_default();
            if let Err(error) = write_private(folder, file, &text) {
                tracing::warn!("[host] could not save the profile: {error}");
            }
        }
        self.kept.send_replace(profile);
    }

    /// The profile now and after every change.
    pub fn watch(&self) -> watch::Receiver<Profile> {
        self.kept.subscribe()
    }
}

fn load(file: &Path) -> Profile {
    // Missing or unreadable: an empty profile, and the next save writes a good file.
    let Ok(text) = std::fs::read_to_string(file) else { return Profile::default() };
    if text.len() > FILE_MAX {
        return Profile::default();
    }
    serde_json::from_str::<Value>(&text).map(|v| profile_of(&v)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PNG: [u8; 16] = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82];

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn webp() -> Vec<u8> {
        [b"RIFF".as_slice(), &[1, 0, 0, 0], b"WEBPVP8 "].concat()
    }

    #[test]
    fn keeps_a_png_or_webp_data_url_whose_bytes_are_one() {
        let png = format!("data:image/png;base64,{}", b64(&PNG));
        let webp = format!("data:image/webp;base64,{}", b64(&webp()));
        assert_eq!(picture_of(&json!(png)), Some(png.clone()));
        assert_eq!(picture_of(&json!(webp)), Some(webp));
    }

    #[test]
    fn refuses_another_kind_a_lying_type_a_link_and_a_huge_picture() {
        let svg = format!("data:image/svg+xml;base64,{}", b64(b"<svg/>"));
        assert_eq!(picture_of(&json!(svg)), None);
        assert_eq!(picture_of(&json!(format!("data:image/jpeg;base64,{}", b64(&PNG)))), None);
        assert_eq!(picture_of(&json!("https://example.com/me.png")), None);
        let huge = [PNG.as_slice(), &vec![0; PICTURE_MAX]].concat();
        assert_eq!(picture_of(&json!(format!("data:image/png;base64,{}", b64(&huge)))), None);
        let fits = [PNG.as_slice(), &vec![0; 30_000]].concat();
        assert!(picture_of(&json!(format!("data:image/png;base64,{}", b64(&fits)))).is_some());
        assert_eq!(picture_of(&json!(format!("data:image/png;base64,{}<script>", b64(&PNG)))), None);
        assert_eq!(picture_of(&json!(42)), None);
    }

    #[test]
    fn tidies_the_name_and_drops_a_bad_picture() {
        assert_eq!(profile_of(&json!({ "name": "  Ada \n Lovelace ", "picture": "nope" })), Profile { name: "Ada Lovelace".into(), picture: None });
        assert_eq!(profile_of(&json!({ "name": "x".repeat(NAME_MAX + 20) })).name.len(), NAME_MAX);
        assert_eq!(profile_of(&Value::Null), Profile::default());
    }

    #[test]
    fn is_empty_when_its_file_is_missing_broken_or_far_too_big() {
        let at = tempfile::tempdir().unwrap();
        assert_eq!(ProfileStore::new(Some(at.path().to_owned())).load(), Profile::default());
        std::fs::write(at.path().join("profile.json"), "{not json").unwrap();
        assert_eq!(ProfileStore::new(Some(at.path().to_owned())).load(), Profile::default());
        let big = json!({ "name": "x", "more": "y".repeat(2_000_000) }).to_string();
        std::fs::write(at.path().join("profile.json"), big).unwrap();
        assert_eq!(ProfileStore::new(Some(at.path().to_owned())).load(), Profile::default());
    }

    #[test]
    fn saves_to_profile_json_and_reads_it_back_after_a_restart() {
        let at = tempfile::tempdir().unwrap();
        let png = format!("data:image/png;base64,{}", b64(&PNG));
        ProfileStore::new(Some(at.path().to_owned())).save(&json!({ "name": "Ada", "picture": png }));
        let written: Value = serde_json::from_str(&std::fs::read_to_string(at.path().join("profile.json")).unwrap()).unwrap();
        assert_eq!(written, json!({ "name": "Ada", "picture": png }));
        assert_eq!(ProfileStore::new(Some(at.path().to_owned())).load(), Profile { name: "Ada".into(), picture: Some(png) });
    }

    #[test]
    fn tells_every_window_that_watches_and_stops_telling_one_that_left() {
        let at = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(Some(at.path().to_owned()));
        let mut first = store.watch();
        let second = store.watch();
        assert_eq!(first.borrow_and_update().name, "");
        store.save(&json!({ "name": "Ada" }));
        assert!(first.has_changed().unwrap());
        assert_eq!(first.borrow_and_update().name, "Ada");
        assert_eq!(second.borrow().name, "Ada");
        drop(second);
        store.save(&json!({ "name": "Grace" }));
        assert_eq!(first.borrow_and_update().name, "Grace");
    }

    #[test]
    fn keeps_the_profile_in_memory_when_it_has_no_folder() {
        let store = ProfileStore::new(None);
        store.save(&json!({ "name": "Ada" }));
        assert_eq!(store.load(), Profile { name: "Ada".into(), picture: None });
    }
}
