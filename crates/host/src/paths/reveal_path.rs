//! A path to show in the file manager: absolute, `~` expanded.

use std::path::Path;

use super::{PathError, expand_home_path};

pub fn revealable_path(value: &str) -> Result<String, PathError> {
    if value.contains('\0') {
        return Err(PathError::new("Reveal path must be absolute"));
    }
    let expanded = expand_home_path(value);
    if !Path::new(&expanded).is_absolute() {
        return Err(PathError::new("Reveal path must be absolute"));
    }
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_absolute_paths_and_rejects_relative_ones() {
        let absolute = if cfg!(windows) { "C:\\work\\project" } else { "/work/project" };
        assert_eq!(revealable_path(absolute).unwrap(), absolute);
        assert!(revealable_path("../project").unwrap_err().0.contains("absolute"));
        assert!(revealable_path(&format!("{absolute}\0.exe")).unwrap_err().0.contains("absolute"));
    }

    #[test]
    fn expands_a_stored_home_relative_project_path() {
        let expected = crate::home_dir().join("Developer/harness");
        assert_eq!(revealable_path("~/Developer/harness").unwrap(), expected.to_string_lossy());
    }
}
