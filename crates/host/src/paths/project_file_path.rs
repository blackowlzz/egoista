//! A file a window names inside the project it has open: absolute, local, and inside the
//! project both by its name and after following links.

use std::path::{Path, PathBuf};

use super::{PathError, expand_home_path};

/// Which path rules a path follows: a project stored as `C:\…` is a Windows one whatever
/// computer reads it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Posix,
    Win32,
}

impl Flavor {
    fn sep(self) -> char {
        match self {
            Flavor::Posix => '/',
            Flavor::Win32 => '\\',
        }
    }

    fn is_absolute(self, path: &str) -> bool {
        match self {
            Flavor::Posix => path.starts_with('/'),
            Flavor::Win32 => path.starts_with(['/', '\\']) || drive(path).is_some_and(|_| path[2..].starts_with(['/', '\\'])),
        }
    }

    fn is_separator(self, c: char) -> bool {
        c == '/' || (self == Flavor::Win32 && c == '\\')
    }

    /// The path made absolute and normal (`.` and `..` resolved): (its drive, its parts).
    fn resolve(self, path: &str) -> (Option<String>, Vec<String>) {
        let (drive, rest) = match self {
            Flavor::Win32 => match drive(path) {
                Some(d) => (Some(d.to_ascii_uppercase()), &path[2..]),
                None => (None, path),
            },
            Flavor::Posix => (None, path),
        };
        let mut parts: Vec<String> = Vec::new();
        for part in rest.split(|c| self.is_separator(c)) {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                part => parts.push(part.to_owned()),
            }
        }
        (drive, parts)
    }

    fn join(self, drive: &Option<String>, parts: &[String]) -> String {
        let sep = self.sep();
        let body: String = parts.iter().map(|p| format!("{sep}{p}")).collect();
        let body = if body.is_empty() { sep.to_string() } else { body };
        format!("{}{body}", drive.as_deref().unwrap_or(""))
    }

    fn same(self, a: &str, b: &str) -> bool {
        match self {
            Flavor::Posix => a == b,
            Flavor::Win32 => a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase(),
        }
    }
}

fn drive(path: &str) -> Option<String> {
    let mut chars = path.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => Some(format!("{letter}:")),
        _ => None,
    }
}

fn windows_path(value: &str) -> bool {
    drive(value).is_some() && value[2..].starts_with(['/', '\\'])
}

fn network_path(value: &str) -> bool {
    value.starts_with("\\\\") || value.starts_with("//")
}

fn safe_path(value: &str) -> Result<&str, PathError> {
    if value.is_empty() || value.encode_utf16().count() > 32_768 || value.contains('\0') {
        return Err(PathError::new("Invalid project file path"));
    }
    Ok(value)
}

/// Strips Windows' verbatim prefix from a canonical path (`\\?\C:\…` → `C:\…`).
pub(crate) fn plain(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Whether `candidate` is `root` or inside it (both canonical).
pub(crate) fn inside(root: &Path, candidate: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

/// The file a window names, checked to be inside the project. Paths that don't exist on this
/// computer (a project from another platform among them) keep the check by name.
pub async fn project_file_path(value: &str, project_root: &str) -> Result<String, PathError> {
    let file = safe_path(value)?;
    let root = expand_home_path(safe_path(project_root)?);
    let flavor = if windows_path(&root) { Flavor::Win32 } else { Flavor::Posix };
    if !flavor.is_absolute(&root) || !flavor.is_absolute(file) {
        return Err(PathError::new("Project file paths must be absolute"));
    }
    if network_path(&root) || network_path(file) {
        return Err(PathError::new("Network file paths are not allowed"));
    }
    let (root_drive, root_parts) = flavor.resolve(&root);
    let (file_drive, file_parts) = flavor.resolve(file);
    let outside = || PathError::new("File path is outside the selected project");
    let same_drive = match (&root_drive, &file_drive) {
        (Some(a), Some(b)) => a == b,
        (None, None) => true,
        _ => false,
    };
    if !same_drive
        || file_parts.len() < root_parts.len()
        || !root_parts.iter().zip(&file_parts).all(|(a, b)| flavor.same(a, b))
    {
        return Err(outside());
    }
    let root = flavor.join(&root_drive, &root_parts);
    let candidate = flavor.join(&file_drive, &file_parts);

    // The check by name alone lets a link inside the project point outside it: resolve both
    // sides and confine again in this computer's terms.
    let resolved = tokio::task::spawn_blocking({
        let (root, candidate) = (root.clone(), candidate.clone());
        move || (std::fs::canonicalize(root).ok(), std::fs::canonicalize(candidate).ok())
    })
    .await
    .unwrap_or((None, None));
    let (Some(resolved_root), Some(resolved_candidate)) = resolved else { return Ok(candidate) };
    let (resolved_root, resolved_candidate) = (plain(resolved_root), plain(resolved_candidate));
    if !inside(&resolved_root, &resolved_candidate) {
        return Err(outside());
    }
    Ok(resolved_candidate.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accepts_windows_and_macos_files_inside_their_selected_project() {
        assert_eq!(project_file_path("E:\\work\\site\\src\\index.ts", "E:\\work\\site").await.unwrap(), "E:\\work\\site\\src\\index.ts");
        assert_eq!(
            project_file_path("/Users/blue/work/site/src/index.ts", "/Users/blue/work/site").await.unwrap(),
            "/Users/blue/work/site/src/index.ts"
        );
    }

    #[tokio::test]
    async fn rejects_traversal_sibling_drive_relative_and_network_paths() {
        for (file, root) in [
            ("E:\\work\\site\\..\\secret.txt", "E:\\work\\site"),
            ("E:\\work\\sibling\\secret.txt", "E:\\work\\site"),
            ("C:\\work\\site\\secret.txt", "E:\\work\\site"),
            ("src\\index.ts", "E:\\work\\site"),
            ("\\\\server\\share\\index.ts", "E:\\work\\site"),
            ("/work/site2/x", "/work/site"),
            ("", "/work/site"),
        ] {
            assert!(project_file_path(file, root).await.is_err(), "{file}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn expands_a_stored_home_relative_project_before_validating_the_file() {
        let file = crate::home_dir().join("Developer").join("site").join("src").join("index.ts");
        let file = file.to_string_lossy().into_owned();
        assert_eq!(project_file_path(&file, "~/Developer/site").await.unwrap(), file);
        let error = project_file_path("/tmp/Developer/site/secret.ts", "~/Developer/site").await.unwrap_err();
        assert!(error.0.contains("outside"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_a_link_inside_the_project_that_resolves_outside_it() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "x").unwrap();
        let link = root.path().join("link.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let root_text = root.path().to_string_lossy().into_owned();
        assert!(project_file_path(&link.to_string_lossy(), &root_text).await.unwrap_err().0.contains("outside"));
        assert!(project_file_path(&secret.to_string_lossy(), &root_text).await.unwrap_err().0.contains("outside"));
        let inside_file = root.path().join("ok.txt");
        std::fs::write(&inside_file, "x").unwrap();
        let resolved = project_file_path(&inside_file.to_string_lossy(), &root_text).await.unwrap();
        assert_eq!(PathBuf::from(resolved), std::fs::canonicalize(&inside_file).unwrap());
    }
}
