//! A file pasted into the composer, kept in the app's data folder for good (transcripts keep
//! its path; only their owner can tell when it's no longer used, so age alone never prunes it).

use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use super::PathError;

pub const MAX_PASTED_FILE_BYTES: usize = 25 * 1024 * 1024;

/// What the window sends for a pasted file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastedPayload {
    pub name: String,
    pub r#type: String,
    pub bytes: Vec<u8>,
}

/// A pasted file checked and named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastedFile {
    pub bytes: Vec<u8>,
    pub name: String,
}

/// Saves a pasted file under `user_data/pasted-files` with a unique name; its path.
pub async fn save_pasted_file(user_data: &Path, payload: PastedPayload) -> Result<PathBuf, PathError> {
    let file = pasted_file(payload)?;
    let directory = user_data.join("pasted-files");
    let destination = directory.join(format!("{}-{}", uuid::Uuid::new_v4(), file.name));
    let target = destination.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        options.open(&target)?.write_all(&file.bytes)
    })
    .await
    .map_err(|e| PathError(e.to_string()))?
    .map_err(|e| PathError(e.to_string()))?;
    Ok(destination)
}

/// Checks a pasted file: not empty, at most 25 MB, an image only when its bytes are that kind
/// of image; names it safely.
pub fn pasted_file(payload: PastedPayload) -> Result<PastedFile, PathError> {
    let PastedPayload { name, r#type, bytes } = payload;
    if bytes.is_empty() || bytes.len() > MAX_PASTED_FILE_BYTES {
        return Err(PathError::new("Pasted file is empty or larger than 25 MB"));
    }
    if r#type.starts_with("image/") {
        let Some(extension) = validated_image_extension(&r#type, &bytes) else {
            return Err(PathError::new("Unsupported pasted image"));
        };
        return Ok(PastedFile { bytes, name: format!("pasted-image{extension}") });
    }
    Ok(PastedFile { bytes, name: safe_file_name(&name) })
}

fn validated_image_extension(kind: &str, bytes: &[u8]) -> Option<&'static str> {
    match kind {
        "image/png" | "image/apng" if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) => Some(".png"),
        "image/avif" if is_avif(bytes) => Some(".avif"),
        "image/x-icon" | "image/vnd.microsoft.icon" if bytes.starts_with(&[0, 0, 1, 0]) => Some(".ico"),
        "image/jpeg" if bytes.starts_with(&[0xff, 0xd8, 0xff]) => Some(".jpg"),
        "image/gif" if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => Some(".gif"),
        "image/webp" if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" => Some(".webp"),
        "image/bmp" if bytes.starts_with(b"BM") => Some(".bmp"),
        _ => None,
    }
}

/// An ISO BMFF `ftyp` box whose major or compatible brands name AVIF.
fn is_avif(bytes: &[u8]) -> bool {
    if bytes.len() < 16 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let declared = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = declared.min(bytes.len()).min(256);
    let mut offset = 8;
    while offset + 4 <= end {
        // Offset 12 is the minor version.
        if offset != 12 && matches!(&bytes[offset..offset + 4], b"avif" | b"avis") {
            return true;
        }
        offset += 4;
    }
    false
}

/// Most file systems cap a name at 255 bytes; the saved name also carries a 37-byte UUID
/// prefix. Keep a safe margin below that.
const MAX_NAME_BYTES: usize = 160;

fn safe_file_name(name: &str) -> String {
    let slashed = name.replace('\\', "/");
    let leaf = slashed.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let cleaned: String = leaf
        .nfc()
        .map(|c| if (c as u32) < 0x20 || c == '\u{7f}' || "<>:\"/\\|?*".contains(c) { '-' } else { c })
        .collect();
    let cleaned = cleaned.trim_start_matches('.').trim();
    // Media previews classify by extension, so truncation shortens only the stem.
    let extension = regex::Regex::new(r"(?i)\.[a-z0-9]{1,15}$").expect("pattern").find(cleaned).map_or("", |m| m.as_str());
    let stem = truncate_utf8(&cleaned[..cleaned.len() - extension.len()], MAX_NAME_BYTES - extension.len());
    let stem = stem.trim();
    let safe = if stem.is_empty() { format!("pasted-file{extension}") } else { format!("{stem}{extension}") };
    let reserved = regex::Regex::new(r"(?i)^(con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)").expect("pattern");
    if reserved.is_match(&safe) { format!("_{safe}") } else { safe }
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    let mut end = 0;
    for (at, c) in value.char_indices() {
        if at + c.len_utf8() > max_bytes {
            break;
        }
        end = at + c.len_utf8();
    }
    &value[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(name: &str, kind: &str, bytes: &[u8]) -> PastedPayload {
        PastedPayload { name: name.into(), r#type: kind.into(), bytes: bytes.to_vec() }
    }

    #[tokio::test]
    async fn stores_unique_attachments_under_durable_app_data() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("app-data");
        let first = save_pasted_file(&data, payload("note.txt", "text/plain", b"retained")).await.unwrap();
        let second = save_pasted_file(&data, payload("note.txt", "text/plain", b"retained")).await.unwrap();
        assert_eq!(first.parent().unwrap(), data.join("pasted-files"));
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "retained");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "retained");
    }

    #[test]
    fn materializes_ordinary_files_with_a_safe_leaf_name() {
        let file = pasted_file(payload("..\\..\\report?.pdf", "application/pdf", b"%PDF-1.7")).unwrap();
        assert_eq!(file.name, "report-.pdf");
        assert_eq!(file.bytes, b"%PDF-1.7");
    }

    #[test]
    fn keeps_the_media_extension_when_a_long_name_is_shortened() {
        let bytes = [0, 0, 0, 24];
        let ascii = pasted_file(payload(&format!("{}.mp4", "a".repeat(200)), "video/mp4", &bytes)).unwrap();
        assert!(regex::Regex::new(r"^a+\.mp4$").unwrap().is_match(&ascii.name));
        assert!(ascii.name.len() <= 160);
        let wide = pasted_file(payload(&format!("{}.webm", "é".repeat(120)), "video/webm", &bytes)).unwrap();
        assert!(wide.name.ends_with(".webm"));
        assert!(wide.name.len() <= 160);
        assert!(!wide.name.contains('\u{FFFD}'));
        assert_eq!(pasted_file(payload(".mp4", "video/mp4", &bytes)).unwrap().name, "mp4");
        assert_eq!(pasted_file(payload("con.txt", "text/plain", &bytes)).unwrap().name, "_con.txt");
    }

    #[test]
    fn keeps_image_magic_byte_validation() {
        let error = pasted_file(payload("fake.png", "image/png", &[1, 2, 3])).unwrap_err();
        assert_eq!(error.0, "Unsupported pasted image");
    }

    #[test]
    fn accepts_the_avif_and_icon_images_the_picker_previews() {
        let avif = [&[0u8, 0, 0, 0x1c][..], b"ftypmif1\0\0\0\0mif1avifmiaf"].concat();
        assert_eq!(pasted_file(payload("photo.avif", "image/avif", &avif)).unwrap().name, "pasted-image.avif");
        assert_eq!(pasted_file(payload("icon.ico", "image/x-icon", &[0, 0, 1, 0, 1])).unwrap().name, "pasted-image.ico");
        let heic = [&[0u8, 0, 0, 0x18][..], b"ftypheic\0\0\0\0heic"].concat();
        assert_eq!(pasted_file(payload("photo.avif", "image/avif", &heic)).unwrap_err().0, "Unsupported pasted image");
    }

    #[test]
    fn rejects_files_above_the_clipboard_bridge_limit() {
        let error = pasted_file(payload("movie.mp4", "video/mp4", &vec![0; MAX_PASTED_FILE_BYTES + 1])).unwrap_err();
        assert!(error.0.contains("larger than 25 MB"));
    }
}
