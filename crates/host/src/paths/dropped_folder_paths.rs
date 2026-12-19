//! Keeps only real folders from an operating-system file drop.

use std::collections::HashSet;

pub const MAX_DROPPED_PROJECT_PATHS: usize = 128;

/// The folders among dropped paths, in drop order, each once, at most 128 looked at.
pub async fn dropped_folder_paths(candidates: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let unique: Vec<String> = candidates
        .iter()
        .filter(|c| !c.is_empty() && seen.insert(c.as_str()))
        .take(MAX_DROPPED_PROJECT_PATHS)
        .cloned()
        .collect();
    tokio::task::spawn_blocking(move || unique.into_iter().filter(|p| crate::is_folder(p)).collect())
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keeps_one_or_many_folders_in_drop_order_and_removes_duplicates() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first").to_string_lossy().into_owned();
        let second = root.path().join("second").to_string_lossy().into_owned();
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        assert_eq!(dropped_folder_paths(std::slice::from_ref(&first)).await, vec![first.clone()]);
        assert_eq!(dropped_folder_paths(&[first.clone(), second.clone(), first.clone()]).await, vec![first, second]);
    }

    #[tokio::test]
    async fn ignores_files_and_paths_that_do_not_exist() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("project").to_string_lossy().into_owned();
        let file = root.path().join("notes.txt").to_string_lossy().into_owned();
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, "not a project folder").unwrap();
        let missing = root.path().join("missing").to_string_lossy().into_owned();
        assert_eq!(dropped_folder_paths(&[file, missing, folder.clone()]).await, vec![folder]);
    }
}
