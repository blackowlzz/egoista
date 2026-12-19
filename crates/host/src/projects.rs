//! New projects: where they go by default, making one (with a repository) and cloning one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::git::{Git, GitError, GitOptions};

/// The folder new projects go in: the first of the usual code folders that exists, else
/// Documents, else home.
pub fn projects_home() -> PathBuf {
    let home = crate::home_dir();
    let mut places: Vec<PathBuf> =
        ["Developer", "Projects", "projects", "Code", "code", "src", "dev"].iter().map(|n| home.join(n)).collect();
    if cfg!(windows) {
        let drive = format!("{}\\", std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned()));
        places.push(home.join("source").join("repos"));
        places.extend(["dev", "code", "src", "Projects"].iter().map(|n| Path::new(&drive).join(n)));
    }
    if let Some(found) = places.into_iter().find(|p| crate::is_folder(p)) {
        return found;
    }
    let documents = home.join("Documents");
    if crate::is_folder(&documents) { documents } else { home }
}

fn windows_refuses(name: &str) -> bool {
    let reserved = regex::Regex::new(r"(?i)^(con|prn|aux|nul|com\d|lpt\d)(\..*)?$").expect("pattern");
    name.contains(['<', '>', '"', '|', '?', '*'])
        || name.chars().any(|c| (c as u32) < 32)
        || name.ends_with(['.', ' '])
        || reserved.is_match(name)
}

fn bad_name(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        return Some("Give it a name.");
    }
    if name.contains(['/', '\\', ':']) || name == "." || name == ".." || name.starts_with('.') {
        return Some("A name can’t start with a dot or have slashes in it.");
    }
    if cfg!(windows) && windows_refuses(name) {
        return Some("Windows won’t take that name.");
    }
    if name.encode_utf16().count() > 120 {
        return Some("That name is too long.");
    }
    None
}

/// A made project (`project.made`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Made {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Made, with something to know about it (no git to set up a repository with).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Made {
    fn error(error: impl Into<String>) -> Self {
        Made { error: Some(error.into()), ..Made::default() }
    }
    fn at(path: &Path) -> Self {
        Made { path: Some(path.to_string_lossy().into_owned()), ..Made::default() }
    }
}

/// Makes a project folder, with a repository on main when `git` is asked for.
pub async fn create_project(git_tool: &Git, parent: &str, name: &str, git: bool) -> Made {
    let trimmed = name.trim();
    if let Some(why) = bad_name(trimmed) {
        return Made::error(why);
    }
    let parent = Path::new(parent);
    if !parent.is_absolute() || !crate::is_folder(parent) {
        return Made::error("That place isn’t a folder.");
    }
    let path = parent.join(trimmed);
    if tokio::fs::symlink_metadata(&path).await.is_ok() {
        return Made::error(format!("{trimmed} is already there."));
    }
    if tokio::fs::create_dir(&path).await.is_err() {
        return Made::error("The folder couldn’t be made there.");
    }
    if git {
        let options = GitOptions::new(&path, Duration::from_secs(10));
        if let Err(error) = git_tool.run(&["init", "-b", "main"], &options).await {
            // The project is made either way; without git it says so.
            if matches!(error, GitError::Missing) {
                return Made {
                    note: Some(format!("Git isn’t installed, so {trimmed} was made without a repository.")),
                    ..Made::at(&path)
                };
            }
            let _ = git_tool.run(&["init"], &options).await;
        }
    }
    Made::at(&path)
}

fn name_of(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let last = url.rsplit(['/', ':']).next().unwrap_or("");
    last.strip_suffix(".git").unwrap_or(last).to_owned()
}

/// Clones a repository into a new folder under `parent`.
pub async fn clone_project(git: &Git, parent: &str, url: &str, name: Option<&str>) -> Made {
    let address = url.trim();
    if !regex::Regex::new(r"^(https://|git@|ssh://)\S+$").expect("pattern").is_match(address) {
        return Made::error("Use an https:// or git@ address.");
    }
    let named = name.map(str::trim).filter(|n| !n.is_empty()).map_or_else(|| name_of(address), str::to_owned);
    let folder = named.trim();
    if let Some(why) = bad_name(folder) {
        return Made::error(why);
    }
    let parent = Path::new(parent);
    if !parent.is_absolute() || !crate::is_folder(parent) {
        return Made::error("That place isn’t a folder.");
    }
    let path = parent.join(folder);
    if tokio::fs::symlink_metadata(&path).await.is_ok() {
        return Made::error(format!("{folder} is already there."));
    }
    let options = GitOptions::new(parent, Duration::from_secs(600)).max_buffer(8 << 20).env("GIT_TERMINAL_PROMPT", "0");
    let target = path.to_string_lossy().into_owned();
    match git.run(&["clone", "--", address, &target], &options).await {
        Ok(_) => Made::at(&path),
        Err(error) => {
            let lines: Vec<&str> = error
                .stderr()
                .split('\n')
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("Cloning into"))
                .collect();
            // git's own reason is its first fatal line; the last line can be the tail of a hint.
            let said = lines.iter().find(|l| l.starts_with("fatal:")).or(lines.last()).copied().unwrap_or("");
            let said = said.strip_prefix("fatal:").map_or(said, str::trim_start);
            let said = crate::cut(said, 200);
            Made::error(if said.is_empty() { "The clone didn’t work.".to_owned() } else { said })
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testkit::{FakeGit, canonical, no_git};

    #[tokio::test]
    async fn sets_up_the_repository_on_main() {
        let parent = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("exit 0");
        let made = create_project(&fake.git(), &parent.path().to_string_lossy(), "shop", true).await;
        assert_eq!(made, Made::at(&parent.path().join("shop")));
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, canonical(&parent.path().join("shop")));
        assert_eq!(&calls[0].1[4..], &["init", "-b", "main"]);
    }

    #[tokio::test]
    async fn is_still_made_without_git_and_says_it_has_no_repository() {
        let parent = tempfile::tempdir().unwrap();
        let made = create_project(&no_git(), &parent.path().to_string_lossy(), "shop", true).await;
        assert_eq!(
            made,
            Made { note: Some("Git isn’t installed, so shop was made without a repository.".into()), ..Made::at(&parent.path().join("shop")) }
        );
        assert!(parent.path().join("shop").is_dir());
    }

    #[tokio::test]
    async fn falls_back_to_a_plain_init_for_an_older_git_and_says_nothing() {
        let parent = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("case \"$*\" in *' -b '*) echo 'unknown switch' >&2; exit 129;; esac; exit 0");
        let made = create_project(&fake.git(), &parent.path().to_string_lossy(), "shop", true).await;
        assert_eq!(made, Made::at(&parent.path().join("shop")));
        assert_eq!(fake.commands().last().unwrap(), &vec!["init".to_owned()]);
    }

    #[tokio::test]
    async fn runs_no_git_for_a_plain_folder_and_refuses_bad_names() {
        let parent = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("exit 0");
        let at = parent.path().to_string_lossy().into_owned();
        assert_eq!(create_project(&fake.git(), &at, "shop", false).await, Made::at(&parent.path().join("shop")));
        assert!(fake.calls().is_empty());
        assert_eq!(create_project(&fake.git(), &at, "shop", false).await, Made::error("shop is already there."));
        assert_eq!(create_project(&fake.git(), &at, ".env", false).await, Made::error("A name can’t start with a dot or have slashes in it."));
        assert_eq!(create_project(&fake.git(), &at, "  ", false).await, Made::error("Give it a name."));
        assert_eq!(create_project(&fake.git(), "relative", "x", false).await, Made::error("That place isn’t a folder."));
    }

    #[tokio::test]
    async fn guards_a_clone_too() {
        let parent = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("exit 0");
        let address = "https://github.com/example/repo.git";
        let made = clone_project(&fake.git(), &parent.path().to_string_lossy(), address, None).await;
        let target = parent.path().join("repo");
        assert_eq!(made, Made::at(&target));
        let (_, args) = fake.calls().remove(0);
        let mut expect: Vec<String> = crate::git::tests::GUARD_ARGS.iter().map(|s| (*s).to_owned()).collect();
        expect.extend(["clone".to_owned(), "--".to_owned(), address.to_owned(), target.to_string_lossy().into_owned()]);
        assert_eq!(args, expect);
    }

    #[tokio::test]
    async fn says_gits_fatal_line_not_the_tail_of_its_hint() {
        let parent = tempfile::tempdir().unwrap();
        let fake = FakeGit::new(
            "printf \"Cloning into 'repo'...\\nfatal: 'https://example.invalid/repo.git' does not appear to be a git repository\\nfatal: Could not read from remote repository.\\n\\nPlease make sure you have the correct access rights\\nand the repository exists.\\n\" >&2; exit 128",
        );
        let made = clone_project(&fake.git(), &parent.path().to_string_lossy(), "https://example.invalid/repo.git", None).await;
        assert_eq!(made, Made::error("'https://example.invalid/repo.git' does not appear to be a git repository"));
    }

    #[tokio::test]
    async fn falls_back_to_the_last_line_when_git_printed_no_fatal_line() {
        let parent = tempfile::tempdir().unwrap();
        let fake = FakeGit::new("echo 'error: something odd' >&2; exit 1");
        let made = clone_project(&fake.git(), &parent.path().to_string_lossy(), "https://example.invalid/repo.git", None).await;
        assert_eq!(made, Made::error("error: something odd"));
    }

    #[test]
    fn names_a_clone_after_its_repository() {
        assert_eq!(name_of("git@github.com:o/shop.git"), "shop");
        assert_eq!(name_of("https://github.com/o/shop/"), "shop");
    }
}
